# Backend Contract

This document defines the architectural contract for operating-system backends.
It is normative for the initial core design; concrete traits will be introduced
only when their ownership and concurrency semantics can be tested.

## Responsibilities

A backend translates native operating-system facilities into backend-independent
core operations. Initial implementations are planned for Linux USBFS and Android
USB Host.

A backend owns and must correctly release all native resources it creates,
including file descriptors, framework handles, claims, transfer submissions,
and event registrations. Native handles must not escape through the public
cross-platform API.

## Required operation groups

1. **Discovery** — enumerate currently observable devices and produce immutable
   `DeviceInfo` snapshots with backend-scoped `DeviceId` values.
2. **Open** — resolve a snapshot identity into an owned device session. A
   successful enumeration does not reserve the device; opening may fail because
   the device disappeared, permissions changed, or another process owns it.
3. **Configuration and interfaces** — expose explicit configuration selection
   and interface claim/release operations. A backend must report kernel-driver
   or platform ownership conflicts rather than silently detaching or stealing
   interfaces.
4. **Transfers** — submit control, bulk, interrupt, and isochronous operations
   with explicit endpoint, direction, buffer, and deadline semantics.
5. **Events** — report disconnect and hotplug events without treating a stale
   `DeviceInfo` snapshot as proof of continued presence.

## Snapshot and open semantics

- Enumeration produces observations, not reservations or persistent handles.
- `DeviceId` is meaningful only for the backend instance and discovery epoch
  documented by that backend. It is not a VID/PID key and must not be reused
  across a disconnect/reconnect boundary.
- `open` must validate that the snapshot belongs to the receiving backend.
  A foreign-backend identity is an invalid argument; a formerly valid identity
  whose device vanished resolves to `NoDevice`.
- Open must acquire all required native resources transactionally. If any
  acquisition step fails, resources acquired earlier in that attempt must be
  released before returning the error.
- A successful open returns one owned session. Cloning a snapshot must never
  duplicate a native handle or interface claim.

## Session and interface transaction semantics

- A backend validates a transition against a cloned candidate `SessionState`
  before issuing the native operation. This prevents invalid local requests
  from reaching the device while keeping the committed state untouched.
- After the native operation succeeds, the backend replaces the committed
  state with the candidate. It must never commit before native success.
- A failed configuration, claim, alternate-setting, or release operation must
  leave the corresponding recorded state unchanged. The test-only fake backend
  in `crates/nrusb-core/tests/backend_contract.rs` exercises this ordering.
- A claim is owned by exactly one session. A release from another session must
  not affect it.
- The backend must not silently detach a kernel driver, bypass Android USB Host
  permission, or claim an interface on behalf of another process.
- Orderly close stops new submissions, resolves or cancels in-flight transfers,
  releases claims, then closes the native handle. Any failed explicit cleanup
  must remain observable; Drop is only a best-effort fallback.
- Disconnect invalidates the session. The backend must not issue further
  device requests against a disconnected handle.

## Linux USBFS prototype boundary

The experimental `nrusb-linux` crate discovers devices through USB sysfs and
opens the corresponding device node under `/dev/bus/usb`. Enumeration snapshots
are scoped to the most recent successful enumeration of that backend instance.
The opened file descriptor is owned by a non-cloneable handle and is closed by
RAII when that handle is dropped.

Stage 7 adds synchronous `USBDEVFS_CONTROL`, device-descriptor retrieval,
configuration selection/clearing, interface claim/release, and alternate
setting selection. A per-handle mutex serializes control requests with session
transitions. Configuration/interface state is validated on a cloned candidate,
the ioctl is issued, and local state is committed only after native success.
A failed ioctl therefore leaves the recorded session state unchanged.

The USBFS claim operation does not detach a kernel driver. A claim conflict is
returned to the caller. The narrow ioctl module is the only location permitting
unsafe code; buffers and UAPI structures remain alive for each synchronous
syscall. Native errno values are translated into portable `ErrorKind` values.

Stage 9 adds synchronous bulk and single-shot interrupt endpoint transfers.
The backend snapshots endpoint addresses, transfer types, interface numbers,
and alternate settings from the validated configuration model when the
configuration is selected. A transfer is accepted only for an endpoint in the
currently selected alternate setting of an interface claimed by this handle.
The endpoint address carries the IN/OUT direction bit. Bulk and interrupt
operations share USBDEVFS_BULK; the Linux USBFS implementation dispatches an
interrupt endpoint to an interrupt URB. A per-handle mutex serializes endpoint
I/O with configuration, alternate-setting, and release operations. Short
transfers return their actual byte count.

Stage 10 factors the USBFS endpoint ioctl through an injectable operation
boundary so timeout, stall, disconnect, permission, busy, zero-length,
partial-completion, and invalid completion outcomes can be tested without
hardware. The same boundary tests that endpoint preflight failures do not
invoke the native operation, and that session plus endpoint metadata locks
remain held through synchronous completion. Isochronous and asynchronous URB
submission/reaping remain unimplemented.

Stage 11 adds checked conversion of caller buffer lengths to the USBFS
`unsigned int` request field without imposing an undocumented fixed transfer
ceiling. It also adds explicit `clear_halt` for validated, claimed bulk and
interrupt endpoints. The operation uses `USBDEVFS_CLEAR_HALT`, preserving the
kernel's endpoint data-toggle bookkeeping, and is serialized against transfers
and interface/configuration changes. A stalled transfer remains a `Pipe` error;
callers may explicitly clear the halt and retry. The backend does not retry
implicitly because replaying an OUT transfer may duplicate device-side effects.

Stage 12 introduces the experimental asynchronous URB ownership foundation.
Prepared requests use separately heap-owned URB descriptors and data buffers;
their addresses remain stable when queue entries move or the queue grows. Only
bulk and interrupt endpoints are accepted in this foundation. Submission and
cancellation are represented as explicit state transitions, and a cancellation
request does not release the URB or buffer. Ownership ends only after a
completion has been reaped. A reaped completion is retired exactly once, even
when its reported actual length is malformed. Native SUBMITURB, DISCARDURB,
and REAPURBNDELAY calls are deliberately deferred; this stage does not yet
perform asynchronous I/O.

Stage 8 adds live configuration descriptor retrieval using a two-request
GET_DESCRIPTOR sequence. The backend fetches and validates the nine-byte
configuration header, bounds the descriptor index using the enumeration
snapshot's configuration count, then fetches exactly wTotalLength bytes.
The complete descriptor hierarchy is parsed before the raw descriptor bytes
are returned. The two requests are serialized under the handle mutex.
A separate verification operation compares the live device descriptor with
the sysfs enumeration snapshot and reports mismatches as InvalidData.

Bulk and interrupt synchronous transfers are implemented. Isochronous
transfers, native asynchronous URB submission/reaping, hotplug/event handling,
explicit kernel-driver management, and orderly fallible close are not
implemented. The backend remains experimental and is not integrated into the
stable public facade. Real-device permission, claim, disconnect, and descriptor
tests remain required before hardware conformance can be claimed.

## Error translation

Backends map native errors to `ErrorKind`. The mapping must preserve the
distinction between at least: no device, access denied, busy, timeout,
cancellation, unsupported operation, invalid parameters, malformed data, and
I/O failure.

Native error codes may be retained as diagnostic detail in backend-specific
tracing, but must not define portable control flow in the public API. Error
mapping must be deterministic and covered by backend-specific tests.

## Concurrency and cancellation

The contract must define whether an operation is synchronous or submitted,
when its buffer may be reused, and what cancellation completion means. A
cancellation request is not itself proof that the native transfer has stopped.
Buffers and transfer state remain owned until the backend confirms completion
or safely reaps the operation.

Disconnect, cancellation, timeout, close, and completion may race. Each
submitted transfer must produce exactly one terminal result. A backend must
serialize session state transitions and document which operation wins when
terminal events race.

## Platform constraints

- Linux USBFS permissions and interface ownership are explicit runtime
  constraints; the backend must not assume root privileges.
- Android USB Host permission is granted per device through the Android
  framework. Permission is not equivalent to unrestricted access to every
  interface or endpoint.
- A platform limitation must be surfaced as `NotSupported`; it must not be
  emulated with behavior that violates USB transfer semantics.

## Implementation gate

A backend trait may be stabilized only after:
- open/close and disconnect races have deterministic tests;
- interface ownership and release behavior are specified;
- transfer buffer lifetime and cancellation semantics are specified;
- backend errors have tested mappings to `ErrorKind`;
- the same core contract can be implemented without platform-specific types.

The conformance scenarios and required evidence are tracked in
[`backend-conformance.md`](backend-conformance.md). Until that gate is met,
backend-facing interfaces remain experimental and must not be presented as a
stable public API.

## Asynchronous URB native boundary status

The Linux backend now has queue-level native USBFS primitives for submitting,
cancelling, and nonblocking-reaping bulk/interrupt URBs. A returned completion
pointer is accepted only when it matches a currently owned pinned descriptor.
The queue retains the URB and data buffer until reaping returns ownership.

These primitives are not yet wired into LinuxDeviceHandle. The backend must
still serialize asynchronous operations against configuration/interface
changes, synchronous transfers, close, and disconnect, and must prove safe
cleanup when the handle is dropped with URBs outstanding. Do not treat this
as a complete public asynchronous transfer API.
