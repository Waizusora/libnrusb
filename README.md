# libnrusb

**Native Rust USB Library** — an independent, idiomatic Rust USB library.

libnrusb aims to provide safe, modern USB device discovery and communication with capabilities comparable to libusb, without being a binding, port, or derivative implementation of libusb.

## Project status

Early development. The public API and backend architecture are not stable yet. No hardware-support or production-readiness claims are made at this stage.

## Design goals

- A native Rust API built around ownership, borrowing, and explicit lifetimes.
- Synchronous and asynchronous transfer interfaces.
- Device discovery, descriptor parsing, configuration and interface management.
- Control, bulk, interrupt, and isochronous transfers.
- Timeouts, cancellation, hotplug notification, and disconnect recovery.
- A backend-independent core with operating-system-specific implementations.
- Thorough unit, integration, fuzz, differential, and hardware testing.

## Initial platform priorities

The initial engineering targets are Linux and Android on AArch64 and x86-64. Windows, macOS, and BSD are planned after the core and initial backends mature.

## Independence and compatibility

libnrusb is developed independently in Rust. USB specifications and official operating-system documentation are the normative technical references. libusb may be used as an external behavioral comparison target in tests, but its source code is not used as an implementation base. Compatibility testing does not replace specification review or hardware validation.

## Workspace

- `crates/nrusb-core`: backend-independent foundational types.
- `crates/nrusb-linux`: experimental Linux USBFS discovery, owned device-node handles, synchronous control transfers, device-descriptor retrieval and verification, full configuration-descriptor retrieval and validation, configuration selection, interface claim/release/alternate-setting operations, synchronous bulk/interrupt endpoint transfers, and device-handle-integrated asynchronous bulk/interrupt URBs with prepare, submit, prepared-discard, cancel, and nonblocking reap operations. Isochronous transfers and hardware validation remain outstanding.
- `crates/nrusb`: public facade crate.

Additional crates and backends will be introduced as their boundaries are validated during the staged implementation.

## Build and test

Requires a stable Rust toolchain.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check -p nrusb --target aarch64-unknown-linux-gnu
```

For cross-target checks, install the target first with `rustup target add`.

## License

MIT. See [LICENSE](LICENSE).

Copyright (c) 2026 Libnrusb Contributor.


Inspired by uutils.
Due to the potential complexity of the implementation, AI is used.
