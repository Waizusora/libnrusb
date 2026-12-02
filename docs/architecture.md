# Architecture

## Principles

1. Keep USB protocol and device-model logic independent from operating-system APIs.
2. Put privileged or unsafe operating-system interactions behind narrow backend interfaces.
3. Make resource ownership explicit: contexts, devices, handles, claimed interfaces, and in-flight transfers must have documented lifetimes.
4. Keep synchronous and asynchronous transfer semantics consistent.
5. Treat disconnect, cancellation, timeout, short transfer, and partial isochronous completion as explicit outcomes.
6. Parse untrusted descriptors with checked bounds and lengths; never assume descriptor data is well-formed.
7. Do not claim cross-platform support until each backend passes its own tests.

## Planned layers

- Public facade: ergonomic Rust API and stable user-facing types.
- Core: device identity, descriptors' common model, errors, and backend traits.
- Protocol modules: descriptor decoding and transfer representation.
- Backends: experimental Linux USBFS discovery/open and synchronous control/interface prototype, Android USB Host integration, and later other OS APIs.
- Test infrastructure: deterministic unit tests, fuzzing, backend integration tests, differential comparison, and physical-device validation.

## Descriptor and configuration model

The protocol layer parses the standard device and configuration descriptors with checked bounds. The configuration model preserves descriptor order, interface alternate settings, endpoint relationships, and opaque class-specific descriptors. Structural validation is separated from rules that require negotiated speed or USB revision; those checks must not be guessed from a descriptor buffer alone.

The model is backend-independent and owns its collections while opaque descriptor views borrow the original configuration buffer. Callers must therefore keep the source buffer alive for as long as those views are used.

## Device session state

The core provides a backend-independent session state machine for configuration selection, interface claims, alternate settings, orderly close, and disconnect invalidation. It records transitions only; it does not issue control requests or acquire operating-system resources. A backend performs the native operation first and commits the corresponding state transition only after success. Exclusive mutable access serializes transitions in the basic model; shared or asynchronous backends must provide synchronization and terminal-completion rules.

The Linux USBFS prototype holds a per-handle mutex across each synchronous control or interface operation. Candidate session state is validated before the ioctl and committed only after native success. Its unsafe syscall boundary is isolated in the Linux backend crate.

## Backend boundary

The core must not depend directly on Linux USBFS, Android framework classes, Windows APIs, or Apple IOKit. Backend-specific code owns OS handles and converts native completion/error states into documented core results. Backend traits are gated on deterministic conformance tests for snapshot/open races, transactional session changes, cleanup, transfer lifetimes, cancellation, and error mapping. See `backend-contract.md` and `backend-conformance.md`.

## USB correctness

USB specifications are normative. libusb can be used as an independently executed behavioral oracle for selected tests. Its implementation source is not a source of code or design text to translate mechanically.

## Safety review

Every unsafe block must have a local safety justification. Raw descriptor buffers and transfer buffers must be bounds-checked. Cancellation and device disconnect races require explicit tests before asynchronous APIs are stabilized.
