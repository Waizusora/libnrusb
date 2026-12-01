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

## Error translation

Backends map native errors to `ErrorKind`. The mapping must preserve the
distinction between at least: no device, access denied, busy, timeout,
cancellation, unsupported operation, invalid parameters, malformed data, and
I/O failure.

Native error codes may be retained as diagnostic detail in backend-specific
tracing, but must not define portable control flow in the public API.

## Concurrency and cancellation

The contract must define whether an operation is synchronous or submitted,
when its buffer may be reused, and what cancellation completion means. A
cancellation request is not itself proof that the native transfer has stopped.
Buffers and transfer state remain owned until the backend confirms completion
or safely reaps the operation.

Disconnect, cancellation, timeout, and completion may race. The core must
deliver at most one terminal outcome for each submitted transfer.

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
