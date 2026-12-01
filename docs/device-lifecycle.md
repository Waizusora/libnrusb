# Device and Resource Lifecycle

## Enumeration snapshots

Enumeration returns snapshots, not leases. A `DeviceInfo` value describes a
device observed at a point in time. The device may disconnect immediately after
enumeration, and a later open operation must handle that race.

`DeviceId` is opaque and scoped to its `BackendId`. It is suitable for
matching records and routing an open request within the same backend instance.
It is not promised to survive unplug/replug, reboot, port changes, or backend
reinitialization.

## Ownership model

The intended public ownership hierarchy is:

- a context owns backend instances and discovery/event resources;
- a device snapshot is immutable and owns no native resource;
- an opened device session owns the native open handle;
- claimed interfaces are session-scoped resources with explicit release;
- submitted transfers own or borrow buffers under a documented completion
  contract and remain tracked until terminal completion.

The exact Rust types and whether shared ownership is needed will be selected
after backend prototypes. No raw native handle is exposed as a portable API.

## Session state transitions

The core session state model distinguishes `Open`, `Closing`, `Closed`, and `Disconnected`.

- Configuration changes are permitted only while open and with no claimed interfaces.
- Claiming an interface requires an active matching configuration and starts at alternate setting zero.
- Alternate-setting changes require an existing alternate and an interface claim owned by the session.
- Configuration changes and orderly close are rejected while interfaces remain claimed.
- Orderly close has separate begin and finish transitions so a backend can stop submissions, resolve in-flight work, and release native resources between them.
- Disconnect invalidates the configuration and local interface-claim records without attempting further native release operations.

`SessionState` is bookkeeping, not a native handle. Backends must perform the native operation before committing a transition. The basic state object uses exclusive mutable access; a backend exposing concurrent operations must serialize mutations and define how completion, cancellation, close, and disconnect races are resolved.

## Close and release

Closing a session must stop accepting new operations. The backend must then
resolve or cancel in-flight operations and release claimed interfaces and native
resources in a deterministic order. Destructors provide a best-effort fallback;
fallible release operations must also be available where the operating system
can report errors.

A failed explicit release must not cause the library to pretend that the
interface or handle was successfully released.

## Disconnect

Disconnect invalidates the active session and all resources tied to it.
Operations that have not reached a terminal state must resolve exactly once,
normally as `NoDevice`, unless a stronger already-observed terminal result
(such as a completed transfer) has won the race.

A reconnected device is a new observation. The library must not silently reuse
an old session or assume that a newly enumerated device is the same physical
unit solely because its vendor and product identifiers match.

## Interface ownership

Claiming an interface is an explicit operation. The library must not silently
detach a kernel driver or bypass Android permission and interface restrictions.
Release is tied to the session that acquired the claim. Competing claims must
produce a defined busy or access error.

## API stability gate

The ownership model is not complete until tests cover:
- device removal between enumeration and open;
- removal during an active transfer;
- close with transfers in flight;
- repeated claim/release and failed release;
- cancellation racing with completion and disconnect;
- reconnect with identical VID/PID but a different device identity.
