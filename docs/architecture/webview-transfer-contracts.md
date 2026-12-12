# Webview edit and transfer contracts

This document fixes the core ownership seams for web preview/edit and recursive transfers. The
contracts live in `robotou-core`; they contain no HTTP route, bearer token, shell command, or generic
host-to-host operation.

HTML/Markdown preview content may load internet resources, but it remains on the isolated content
origin. That permission does not add a robotou API/token bridge or enlarge these core interfaces.

## Document editing

A web preview receives an app-issued `DocumentRef` (`DocumentId` plus
`DocumentGeneration`). It does not identify a document with a URL or filesystem path. The owning
editor pane implements three optional `Pane` methods:

1. `web_document_snapshot` reads authoritative text and `EditEpoch`.
2. `apply_web_document` applies text only when `expected_epoch` still matches. It stages one dirty
   editor edit and does **not** save.
3. `save_web_document` saves that exact document and epoch, regardless of the focused tab.

All methods have defaults returning `None`, so existing pane implementations remain valid.
`EditOperationId` lets a controller deduplicate acknowledgements.

Important result examples:

```text
Saved { location: Local }       local file/cache is durable; no host acknowledgement implied
Saved { location: Host }        version-checked host write was acknowledged
SavedLocalHostPending           local cache/journal is durable, host is not acknowledged
Stale                           editor epoch changed; browser draft was not applied/saved
IoFailure                       a definite local or host I/O failure
OutcomeUnknown                  commit might have happened; reconcile, never retry blindly
```

A stale result is concurrency control, not an I/O error. Host success must never be inferred from a
local cache save.

## Transfer ownership and direction

A files pane submits an immutable `TransferRequest`; the app owns the resulting job even if the pane
is replaced. `TransferOperation` permits only:

- local paths to one workspace-relative destination (`Upload`), or
- workspace-relative sources to one local container (`Download`).

There is no arbitrary protocol path, HTTP request, command string, or host-to-host variant.
`workspace_generation` and optional `mark_generation` reject submissions made from stale workspace
or selection state.

The app reports `TransferPaneEvent` through the defaulted `Pane::handle_transfer_event` seam, so
existing pane event matches and pane implementations remain source-compatible. Panes request start,
cancellation, and conflict replies through the corresponding typed `Request` variants and `Ctx`
helpers.

## Inventory policy

`TransferInventory` is deterministic and complete before writes begin. Entries are parent before
child and include empty directories. Regular files carry byte sizes. Intentional omissions remain
reported entries:

- `.git` metadata: `TransferSkipReason::GitMetadata`;
- symbolic links: `SymbolicLink`;
- Windows junctions/reparse points: `JunctionOrReparsePoint`;
- other unsupported special files: `SpecialFile`.

Other hidden and ignored files are not excluded merely because the visible tree hides them. A
truncated or over-limit inventory is not a successful inventory and must not start writes.

## Conflict and cancellation protocol

`TransferConflictReply` carries both a generation-qualified `TransferJobRef` and a
generation-qualified `TransferConflictRef`. A late answer is rejected if either generation changed.
The choices are deliberately separate:

- `Overwrite`: authorize this observed ordinary-file collision, using its checked target version;
- `Skip`: account this file as skipped and continue;
- `Cancel`: stop the job before selecting the next file and invalidate the prompt.

`apply_to_all` is job-local and applies only to remaining ordinary file collisions. It is ignored for
Cancel and never bypasses type, path, protected-target, dirty-buffer, or fresh-version checks.
Cancellation is cooperative at file boundaries: an already active bounded attempt may finish;
already committed files remain; no rollback occurs.

## Accounting

For a complete inventory of regular files:

```text
total = copied + skipped + not_started + failed + outcome_unknown
```

`TransferCounts::is_complete` checks this invariant without overflow. `OutcomeUnknown` is not
`Copied`: it means acknowledgement was lost and read-only reconciliation has not proved the result.
During a cancelled scan, `unscanned_roots` records scope for which an exact file count is unknowable;
it must not be fabricated as `not_started`.

Directories and excluded links, Git metadata, and special entries are reported separately from the
regular-file equation.
