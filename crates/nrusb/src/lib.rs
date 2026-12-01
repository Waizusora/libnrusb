//! Native Rust USB library.
//!
//! The facade re-exports stable cross-platform domain types from the core.
//! Device access, transfers, and backend selection will be exposed only after
//! their ownership and concurrency contracts have been validated.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub use nrusb_core::{BackendId, DeviceDescriptor, DeviceId, DeviceInfo, DeviceSpeed, ErrorKind, UsbError};

/// Version of the public `nrusb` crate.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Version of the backend-independent core crate.
pub const CORE_VERSION: &str = nrusb_core::VERSION;

#[cfg(test)]
mod tests {
    use super::{BackendId, CORE_VERSION, DeviceId, ErrorKind, UsbError, VERSION};

    #[test]
    fn facade_and_core_versions_are_available() {
        assert!(!VERSION.is_empty());
        assert!(!CORE_VERSION.is_empty());
    }

    #[test]
    fn facade_exposes_core_domain_types() {
        let id = DeviceId::new(BackendId::new("test"), 1);
        let error = UsbError::new(ErrorKind::NoDevice);
        assert_eq!(id.backend().as_str(), "test");
        assert_eq!(error.kind(), ErrorKind::NoDevice);
    }
}
