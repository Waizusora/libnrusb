# Backend Conformance Plan

This document defines the evidence required before a backend interface or
concrete backend is considered conformant. It is a test plan, not a claim that
any platform backend has already passed these tests.

## Test layers

1. **Core contract tests** use a deterministic fake native transport to test
   transaction ordering, state changes, and error translation without hardware.
2. **Platform integration tests** exercise the real OS API, permissions,
   interface ownership, disconnect behavior, and resource cleanup.
3. **Hardware tests** validate behavior against physical devices from different
   USB speeds and transfer classes.
4. **Stress and fault-injection tests** force failures and races at every
   acquisition, submission, cancellation, completion, and cleanup boundary.

## Stage 6 Linux prototype coverage

The experimental nrusb-linux crate tests sysfs metadata decoding,
backend-scoped snapshots, device-node opening, stale-snapshot rejection after
re-enumeration, and malformed device-descriptor rejection using temporary
filesystem fixtures. These tests do not replace integration tests against real
sysfs, USBFS permissions, physical disconnects, or actual USB devices.

## Stage 7 Linux USBFS control coverage

The Linux backend now contains a narrow USBFS ioctl boundary and synchronous
operations for control transfers, GET_DESCRIPTOR(Device), configuration
selection/clearing, interface claim/release, and alternate-setting selection.

Automated tests cover control setup-field construction and errno translation.
The implementation serializes all operations through a per-handle mutex and
commits candidate session state only after the matching ioctl succeeds. The
current automated tests do not exercise successful ioctls against a physical
device or fault-inject kernel ioctl failures; those remain platform integration
requirements.

| Case | Expected result |
|---|---|
| Control buffer length differs from wLength | InvalidParameter; no ioctl |
| Device descriptor request returns short data | InvalidData |
| Control transfer reports fewer bytes than requested | Actual length returned to caller |
| Device removed during ioctl | NoDevice |
| Control request stalls | Pipe |
| Claim conflicts with kernel driver or another process | Busy or documented native error; no implicit detach |
| Native claim fails | Session claim count unchanged |
| Native release fails | Claim remains recorded |
| Native configuration/alternate selection fails | Previous session state remains unchanged |
| Invalid local transition | Rejected before ioctl |

## Stage 8 Linux descriptor retrieval coverage

The Linux backend now retrieves configuration descriptors from the live device
using the standard two-step GET_DESCRIPTOR sequence: a nine-byte header request
followed by a request for exactly the advertised wTotalLength. The complete
stream is parsed as a configuration model before its raw bytes are returned.
The two control requests are serialized under the per-handle lock.

Automated mock-transfer tests cover configuration index bounds, setup fields,
short header/body transfers, invalid descriptor type, and malformed interface
hierarchies. The live device descriptor can also be compared with the original
sysfs enumeration snapshot. Physical-device consistency and disconnect tests
remain outstanding.

| Case | Expected result |
|---|---|
| Configuration index is outside bNumConfigurations | InvalidParameter; no control request |
| Configuration header is short or has wrong bLength/type | InvalidData |
| wTotalLength is smaller than the configuration header | InvalidData |
| Full descriptor transfer is short | InvalidData |
| Interface/endpoint hierarchy is malformed | InvalidData |
| Live device descriptor differs from sysfs snapshot | InvalidData |
| Complete configuration stream | Validated raw descriptor bytes returned |

## Stage 9 Linux USBFS endpoint transfer coverage

The Linux backend implements synchronous bulk transfers and single-shot
interrupt transfers. Both use the USBFS bulk-transfer ioctl; the kernel selects
the interrupt path from the endpoint descriptor for interrupt endpoints.
Endpoint metadata is snapshotted from the selected, validated configuration.
Transfers require a claimed interface and the endpoint in its active alternate
setting. The endpoint address supplies the transfer direction. The per-handle
lock serializes transfers with interface/configuration changes and release.

Automated tests cover endpoint address validation, exact direction/address
matching, active interface and alternate-setting lookup, transfer-type
mismatch, zero-length requests, and short-transfer result handling. Native
ioctl success, timeout, stall, and disconnect behavior still require Linux
integration and physical-device tests.

| Case | Expected result |
|---|---|
| Bulk endpoint in active alternate setting | Transfer submitted |
| Interrupt endpoint in active alternate setting | Single-shot interrupt transfer submitted |
| Endpoint belongs to another interface | NotFound; no ioctl |
| Endpoint belongs to an inactive alternate setting | NotFound; no ioctl |
| Interface is not claimed | NotFound; no ioctl |
| Endpoint zero or reserved address bits | InvalidParameter; no ioctl |
| Endpoint transfer type does not match operation | InvalidParameter; no ioctl |
| IN endpoint address | Data copied into caller buffer |
| OUT endpoint address | Caller buffer supplied to device |
| Short packet / partial completion | Actual byte count returned |
| Zero-length transfer | Accepted and actual count returned |
| Timeout | Timeout |
| Endpoint stall | Pipe |
| Device disconnect during transfer | NoDevice |

## Required discovery and open cases

| Case | Expected result |
|---|---|
| Enumerate with no devices | Empty collection, not an error |
| Enumerate multiple devices | Unique identities within the backend's documented scope |
| Open a snapshot from another backend | Invalid parameter; no native resource acquired |
| Open after physical removal | NoDevice |
| Permission revoked before open | AccessDenied |
| Device disappears during multi-step open | NoDevice and all partial resources released |
| Open same device while exclusively owned | Busy or the platform's documented access error |
| Reconnect with identical VID/PID | New observation; old identity/session is not revived |

## Required session and interface cases

| Case | Expected result |
|---|---|
| Select a valid configuration | Native success precedes state commit |
| Native configuration selection fails | Previous state remains unchanged |
| Claim an interface already owned by this session | Busy; no duplicate local claim |
| Claim an interface owned by another process | Busy or AccessDenied; no implicit driver detach |
| Native claim fails | Session claim count remains unchanged |
| Select an alternate setting not present in the active configuration | InvalidParameter; no native request |
| Native alternate-setting request fails | Recorded alternate setting remains unchanged |
| Native release fails | Claim remains recorded and failure is returned |
| Release an interface not owned by the session | NotFound |
| Close with claims or transfers outstanding | Defined cleanup sequence; no premature handle close |
| Disconnect with claims outstanding | Local session invalidated without further device requests |

## Stage 10 Linux USBFS transfer hardening

The synchronous bulk/interrupt ioctl path now has an injectable syscall seam.
Tests can inspect the exact USBFS request fields, simulate IN data delivery,
return partial and zero-length completions, report impossible completion
lengths, and inject timeout, stall, disconnect, permission, and busy errors
without a USB device. The endpoint preflight path is also injectable: tests
prove that unclaimed interfaces, invalid transfer types, and disconnected
sessions do not reach the native operation. A lock-scope test verifies that
session and endpoint metadata remain locked until the synchronous transfer
finishes, preventing configuration, alternate-setting, and release operations
from racing endpoint I/O.

These tests validate the backend's deterministic logic and error translation.
They do not emulate USB host-controller behavior or replace Linux integration
and physical-device tests.

## Stage 11 USBFS transfer limits and endpoint halt recovery

Bulk/interrupt buffer lengths are checked before constructing the USBFS request
and must fit its UAPI `unsigned int` length field. No additional arbitrary
library-wide maximum is imposed. The backend exposes explicit endpoint halt
recovery through `USBDEVFS_CLEAR_HALT`, restricted to a claimed endpoint in
the active alternate setting and to bulk/interrupt transfer types. The kernel
operation clears the halt and resets the endpoint data toggle; the library does
not emulate this with a control request and does not automatically replay a
failed transfer.

Automated injection tests cover zero, ordinary, maximum representable and
out-of-range transfer lengths; exact clear-halt endpoint argument; invalid,
unclaimed and unsupported endpoints; ioctl error translation; lock scope; and
a stall → clear-halt → successful retry sequence. These tests validate local
control flow only, not host-controller recovery or physical-device behavior.

| Case | Expected result |
|---|---|
| Transfer length fits USBFS unsigned-int field | Accepted for native submission |
| Transfer length exceeds USBFS field | InvalidParameter; no ioctl |
| Clear halt on active claimed bulk endpoint | USBDEVFS_CLEAR_HALT submitted |
| Clear halt on active claimed interrupt endpoint | USBDEVFS_CLEAR_HALT submitted |
| Clear halt on unclaimed/inactive/unknown endpoint | Rejected; no ioctl |
| Clear halt on isochronous/control endpoint | InvalidParameter; no ioctl |
| Clear-halt ioctl reports disconnect/permission/busy | NoDevice/AccessDenied/Busy |
| Transfer stalls with EPIPE | Pipe; no automatic retry |
| Explicit clear halt then caller retries | Retry is a new caller-controlled operation |

## Stage 12 asynchronous URB ownership foundation

The experimental `nrusb-linux::urb` module now defines the native base URB
layout and an owned queue for bulk and interrupt requests. Each prepared
request owns a separately allocated URB descriptor and data buffer. Both
addresses remain stable while the queue grows or the owner moves between hash
map buckets. The queue models Prepared → Submitted → CancellationRequested →
reaped completion. Cancellation is nonterminal: buffers are retained until
reaping. A completion removes its entry exactly once, including malformed
completion lengths after native ownership has returned.

Automated tests cover bulk/interrupt UAPI type selection, pointer stability,
endpoint/type validation, ID uniqueness, legal and illegal lifecycle changes,
cancellation lifetime, single terminal completion, impossible actual lengths,
native status mapping, and 32-/64-bit base-URB layout sizes.

This stage provides the queue-level native ioctl boundary for SUBMITURB,
DISCARDURB, and REAPURBNDELAY. The queue validates returned URB pointers against
its owned pinned descriptors before reading kernel-written completion fields.
Submit failure retires the prepared entry; discard failure preserves Submitted;
a successful discard remains nonterminal until reap. Injected tests exercise
these transitions, empty nonblocking reap, unknown pointers, and one-shot
completion. Public device-handle integration, concurrency with session state,
close/disconnect cleanup, and hardware conformance remain outstanding.

| Case | Expected result |
|---|---|
| Prepare bulk or interrupt URB | Owned stable URB and buffer allocated |
| Prepare control/isochronous URB | NotSupported |
| Invalid endpoint address or oversized buffer | Rejected before queue insertion |
| Submit transition from Prepared | State becomes Submitted |
| Duplicate submit or cancellation transition | Busy |
| Cancellation requested | Buffer remains owned until reap |
| Reaped completion | Entry retired exactly once |
| Malformed reaped actual length | Entry retired and InvalidData returned |
| Native negative status | Translated to portable ErrorKind |

## Remaining transfer cases

Isochronous and asynchronous transfer APIs are not implemented yet. Before
those are stabilized, tests must cover all supported transfer types and at least:

- zero-length and maximum-size requests where permitted by the USB rules;
- short packets and partial completion;
- timeout before submission, during transfer, and at completion;
- cancellation before submission, during transfer, and after completion;
- disconnect while queued, submitted, and completing;
- buffer ownership until native completion or safe cancellation reaping;
- exactly one terminal result when cancellation, timeout, disconnect, and
  completion race;
- isochronous per-packet status and actual-length reporting.

## Error mapping requirements

Each backend must have a table mapping native outcomes to ErrorKind, with
tests for every mapping. At minimum, cover:

- device removed or stale handle -> NoDevice;
- missing platform permission -> AccessDenied;
- exclusive resource conflict -> Busy;
- native deadline expiry -> Timeout;
- confirmed cancellation -> Cancelled;
- unsupported OS operation -> NotSupported;
- invalid caller parameters -> InvalidParameter;
- malformed device/protocol data -> InvalidData;
- otherwise unclassified native I/O failure -> Io or Backend, with a
  documented distinction.

## Resource-leak and race checks

Fault injection must fail each native acquisition and cleanup step in turn.
Tests must prove that partial opens do not leak descriptors/handles, failed
explicit releases do not erase ownership state, and Drop remains safe after
partial initialization. Race tests must include:

- open racing with disconnect;
- submit racing with close;
- cancel racing with completion;
- timeout racing with disconnect;
- release racing with disconnect;
- repeated close and repeated disconnect notifications.

## Platform-specific acceptance

### Linux USBFS

- Run without root and verify permission failures are reported accurately.
- Verify interface claim conflicts and kernel-driver behavior without silently
  detaching drivers.
- Verify descriptor retrieval, configuration changes, and interface operations
  on physical devices.
- Verify disconnect and file-descriptor cleanup under forced I/O errors.
- Verify supported transfer behavior using USBFS, not a libusb runtime wrapper.

### Android USB Host

- Verify permission request and denial paths through the Android framework.
- Verify permission is scoped to the selected device and is rechecked on open.
- Verify device detach invalidates the session and outstanding operations.
- Verify only framework-supported operations are exposed; unsupported semantics
  return NotSupported.

## Exit criteria

A backend is eligible for experimental integration only when all applicable
core contract tests pass and platform integration tests have documented results.
It is eligible for a stable public API only after transfer lifetime, cancellation,
close, disconnect, and error-mapping tests pass on each supported target.
Hardware validation is recorded separately and must identify tested devices,
USB speeds, operating-system versions, and transfer types.

## Stage 13A native USBFS URB ioctl boundary

The URB queue now issues the Linux USBFS SUBMITURB, DISCARDURB, and
REAPURBNDELAY ioctl requests. Native descriptors remain pinned and buffers
remain owned until a matching completion pointer is returned by the kernel.
The pointer is checked against the queue's ownership index before kernel-written
status and actual_length fields are read. EAGAIN from nonblocking reap is
reported as no completion. Submit and discard operations commit their state
transitions only after the respective ioctl succeeds.

Injected tests cover submission failure cleanup, successful submission state,
cancellation failure preservation, nonblocking empty reap, unknown completion
pointer rejection, and exactly-once valid completion. These tests do not replace
real USBFS integration or physical-device testing. The primitives are not yet
exposed as LinuxDeviceHandle asynchronous methods; session mutation exclusion,
close/drop cleanup, and disconnect races are next-stage requirements.
