# USB forwarding architecture

## Available sharing modes

The Linux picker currently offers USB serial streams and read-only mounted drives over
a pinned robotou SSH channel. The client confirms the physical device and destination,
then rechecks the device before serving the remote helper. A serial peer receives a PTY.
A drive peer mounts a snapshot of visible names via FUSE and requests file ranges by index.
Local access stays available. Stopping sharing or losing the connection ends the stream.
These modes need matching robotou helpers and use no privileged USB driver operations.

## Planned whole-device forwarding

Whole-device USB forwarding is designed for a Linux device owner and a Linux SSH host. It moves the whole USB device with the kernel USB/IP drivers and installed `usbip` tools; the device is unavailable to local applications while attached remotely.

## Decisions

- robotou will use a narrowly scoped helper, not stock `usbipd`. No routable USB listener, wildcard bind, firewall edit, package installation, system service, or network namespace is introduced.
- The kernel transport is a connected IPv4 TCP pair whose endpoints are both `127.0.0.1`. An AF_UNIX socket is never handed to the USB/IP kernel interface.
- USB bytes will travel over an ordinary process channel on the existing authenticated robotou server/SSH connection. USB mutation will pin one connection generation and will not use replaying connection helpers, a new SSH login, a shell, a kept job, or a terminal.
- Binding to `usbip-host` is global. A competing exporter or unmanaged export is a blocker; robotou will not stop, detach, or unbind another owner's resources.
- Lease ownership includes the app instance, destination/profile, connection generation, operation id, and physical device incarnation. A busid is a topology location, not durable device identity.
- Inventory and configuration are unprivileged. Future privileged entry points are fixed internal helper roles, dispatched before normal application initialization, and accept typed validated operations rather than paths or shell fragments.
- A successful attach eventually requires independent privileged guardians on both sides. Before local mutation, the guardian must own a root journal and lock. Control EOF and generation loss clean up immediately; a monotonic heartbeat has a bounded expiry. A verified root-journal recovery command covers total normal-helper loss. No Rust destructor or cached password is the crash guarantee.
- Local restoration is authoritative and independent of remote cooperation. It restores and verifies the original device/interface bindings. Unknown ownership or a differing restoration result becomes `RecoveryRequired`, never guessed cleanup or an `Available` label.
- Sudo credentials are separate from SSH credentials, memory-only, endpoint-scoped, redacted, and never persisted or placed in argv/environment. There is no system-installed privileged service.
- Conservative safety checks reject busy or uninspectable storage, critical input/network devices, and active consumers. Forwarding does not automatically unmount, kill applications, or promise lossless emergency disconnect.
- Portable lifecycle decisions are made by a pure reducer with typed effects. UI callbacks and asynchronous workers do not independently invent state transitions.
- Each device owner is sequential: at most one non-abandoned operation is live. Cancel, stop, host loss, and unplug record a cleanup target and show cancellation while the current operation settles; only then does the reducer issue preparation release, local restoration/recovery, and remote cleanup one step at a time.
- Physical unplug is only an absence observation. It targets `Missing` but does not manufacture `Restored` or release ownership. A keyed restore/recovery must remove and verify this lease's persistent export and `match_busid` records before release. If another incarnation appears at the same busid, cleanup never applies the unplugged device's saved drivers to that replacement.
- A remote operation that passes its deadline is abandoned: its transport is closed, the remote fact becomes unknown, and reconciliation remains mandatory. Cleanup may continue, but a late abandoned result is diagnostic only and can never prove `Clean`. Remote work dispatched before close can still complete, so its late acquisition invalidates earlier reconciliation evidence. A timed-out local mutation is never raced; ownership remains in `RecoveryRequired` until that operation settles.
- Cleanup evidence is generation-covered at operation issue time. `Clean` or `Restored` is accepted only from a non-abandoned detach/reconcile or restore/recovery operation covering the current acquisition generation. Any late or unexpected acquisition increments that generation and invalidates older evidence while retaining the reported identity.

The accepted crash guarantee is bounded restoration after crashes of the normal UI, SSH process, server relay, or helper worker, plus same-boot journal recovery. It cannot promise immediate restoration after power loss, a wedged kernel, or simultaneous loss of every privileged restorer.

## Current transport and activation boundary

The USB picker runs a read-only `__usb-probe` on Linux servers advertising
`usb-probe-v1`. It uses an ordinary process on the connected workspace link.
The client and generation are captured together. Changing connections discards
the result. Tool presence says nothing about elevation or driver readiness.

The internal Linux exporter pins a sysfs object, checks its configuration and
prepares a connected IPv4 loopback pair. The temporary listener closes before
negotiation. The [Linux USB/IP import exchange](https://docs.kernel.org/usb/usbip_protocol.html)
is limited to one bus ID. The data channel checks its lease and the original
connection before delivery. It returns credit after consuming each server chunk.

The exporter rechecks the selected device and sends one `import_offer` control
frame on a fresh channel. The 4 KiB control limit applies. The importer checks
the protocol version, independently supplied session ID and lease handle before
writing the USB/IP request. The offer contains the fields needed to reproduce
the 320-byte reply. It excludes serial numbers, boot identity and kernel object IDs.
After this first frame the channel accepts only data for that lease. The importer
compares each reply fragment against the expected bytes, including padding.
Only a complete match creates the second loopback pair. Both sides share a
bounded relay. A lost connection shuts down its own endpoint, while a different
lease cannot read from or shut down that endpoint.

The transport tests exercise a server process channel and a separate isolated
SSH connection. The SSH test drives the importer through a test-only loopback
listener. Device information, the handshake and data cross the same SSH link.
The stream owner must bound blocking reads and writes. The importer checks
the deadline between frames and before releasing the negotiated endpoint.
The privileged helper entry point remains disabled. Both kernel endpoints and
sysfs are simulated. No driver changes or user-facing attach operation are enabled.
Activation still requires journaled handoff, both guardians, restoration,
independent review and two-host hardware validation. The channel checks its
deadline between chunks and during credit waits. It cannot interrupt an
in-progress shared writer call, so guardian expiry must remain independent.

## Pass 1 boundary

Pass 1 supplies only the model and read-only seams:

- `robotou-usb` contains validated `UsbId`/`BusId`, device incarnations, inventory records, typed errors/states/effects, the pure reducer, helper framing types, and fake sysfs/command/clock implementations.
- On Linux, inventory is confined to `/sys`: device links are validated beneath the real device tree and attribute files are opened descriptor-relative with `O_NOFOLLOW`. Expected device, interface, driver, and subsystem links are validated explicitly. Rows are consistency-checked before publication; hot-unplug is isolated to the affected row.
- Boot identity is deliberately a separate provider. Its only production implementation performs the approved fixed read of `/proc/sys/kernel/random/boot_id` before constructing inventory. If that read is unavailable, listing still works with an `Uncertain` boot identity, but the resulting incarnation cannot be reused for mutation or automatic selection.
- Display strings are bounded and sanitized independently from identity evidence. Incarnations retain bounded raw serial bytes, bus/dev numbers, descriptor fields, topology, and boot evidence. Missing or uninspectable class/driver facts are `Unknown`, and an unmanaged `usbip-host` binding is `ForeignExport`; only `Eligible` rows with certain identity may be attached.
- Non-Linux builds return an actionable `Unsupported` error rather than an empty successful inventory.
- Remote host profiles accept validated, normalized, duplicate-free `usb = ["vvvv:pppp"]` selectors. These selectors are approval to try later, not permission to steal or force a device.

There is deliberately no bind/unbind, module loading, sudo/root launch, helper process, TCP endpoint, exporter/importer, guardian, journal, manager, picker, command, auto-attach, or UI mutation path in Pass 1. Those remain unavailable until later passes implement and test the complete safety transaction.

## Local driver guardian boundary

The Linux journal now supports one guarded device on a dedicated control stream.
The guardian holds the exporter and device locks, persists bind and restore intents,
and verifies independent driver observations before releasing the journal.
A renewable five-second monotonic deadline, stop, broken control stream or invalid
frame initiates local settlement and restoration. Only matching session, handle,
lease and increasing counters renew the deadline.

Recovery checks the same boot and caller under lock. It requires proven ownership
before any restore, and exact original bindings before deleting the record.
A replacement device, an unsettled command or conflicting evidence keeps the journal.
This boundary has a simulated driver backend only. A production driver adapter,
privileged process wiring, socket handoff and the remote guardian are still pending.
