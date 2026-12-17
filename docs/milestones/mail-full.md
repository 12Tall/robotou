# MAIL-FULL implementation milestone

MAIL-FULL is delivered as 22 independently reviewable passes, each with its own tests in both
UI surfaces (TUI and Web) and both supported languages. Mail becomes robotou's first bundled, optional
add-on (passes 01–03); features are then added to its shared service.

Decisions taken with the user:

- PGP and S/MIME use the user's own GnuPG keyring through gpg-agent; robotou stores no private keys.
- Send later: a send time that passes while robotou is stopped or locked is not sent unattended;
  on the next start or unlock the user chooses Send now, Reschedule or Keep as draft.
- New-mail notifications show sender and subject while unlocked, nothing while locked.
- One-click unsubscribe (RFC 8058) runs after one confirmation showing the target domain: HTTPS
  only, no redirects, private and loopback addresses refused.

| Pass | Deliverable | Status |
|---:|---|---|
| 00 | Freeze contracts; deterministic Mail fixtures | Done |
| 01 | Neutral host seams and optional registration | Done |
| 02 | Move Mail behind the add-on crate boundary | Not started |
| 03 | Single service owner, stable IDs, versioned sealed storage | Not started |
| 04 | Identities, aliases, and signatures | Not started |
| 05 | Incremental older-mail loading | Not started |
| 06 | Encrypted contacts and autocomplete | Not started |
| 07 | Encrypted offline cache | Not started |
| 08 | Complete-coverage offline search | Not started |
| 09 | IDLE synchronization and authoritative counts | Not started |
| 10 | Desktop notifications | Not started |
| 11 | Templates and undo send | Not started |
| 12 | Durable send later | Not started |
| 13 | Spam handling and reporting | Not started |
| 14 | Safe unsubscribe | Not started |
| 15 | Calendar invitation display and replies | Not started |
| 16 | Local rules with explicit automation consent | Not started |
| 17 | ManageSieve adapter and deployment | Not started |
| 18 | Crypto provider contract and feasibility gate | Not started |
| 19 | OpenPGP/MIME | Not started |
| 20 | S/MIME | Not started |
| 21 | Integration, migration rehearsal, and release gate | Not started |

## Pass 01 implementation note

Turning a bundled add-on on is live. Turning Mail off in Pass 01 persists the explicit choice and
shows a restart-required notice, but intentionally leaves running panes, Web/Agent work and local
listeners untouched until robotou restarts. A disabled cold start constructs none of them. Reliable
live disable belongs to Pass 03's single service owner, generation-scoped handles and cooperative
cancellation; the registry preparation API is reserved for that work.

Mail defaults off for a brand-new profile. Once per profile, when neither an explicit Mail choice
nor the migration marker exists, startup checks only whether `config.toml`, Mail's accounts file, or
at least one saved-session path already exists; it never reads session or vault contents. Existing
profiles are recorded as enabled, while new profiles receive only the marker. Every build makes the
same decision, including builds without Mail, and later starts or workspace switches skip all profile
checks after the marker or an explicit choice exists.

## Pass 00 frozen contracts

Pass 00 records, without changing product behavior:

- TUI dirty composers survive focus/list navigation and block replacement by Mail Agent drafts.
- Selecting a row does not read it; explicit open/double-click does.
- Lock invalidates the shared generation and leaves Web Mail as a redacted locked shell.
- SMTP success followed by uncertain Sent APPEND is success with an explicit unknown copy outcome; it never triggers another send.
- Mail Agent mutations require immutable explicit approval, execute exactly once, and rejection never mutates.
- Web Mail preserves dirty-draft navigation confirmation and reports uncertain Sent-copy outcomes structurally.

Deterministic fixtures live in `crates/robotou-mail/src/testing.rs`: joinable IMAP/SMTP handles, barriers, a saturating manual clock, a frozen v1 vault, mailboxes over 200 messages, UIDVALIDITY resets, sparse UIDs, MIME attachments, and lost acknowledgements. Pass 00 remains awaiting review until its acceptance gates are independently confirmed.
