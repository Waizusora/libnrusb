//! Backend-independent foundations for libnrusb.
//!
//! This crate contains portable USB metadata and error types. Operating-system
//! backends and protocol parsers are added in later stages after their contracts
//! have been specified and tested.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod device;
mod error;
mod identity;

pub use device::{DeviceDescriptor, DeviceInfo, DeviceSpeed};
pub use error::{ErrorKind, UsbError};
pub use identity::{BackendId, DeviceId};

/// Library version information.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_is_not_empty() {
        assert!(!VERSION.is_empty());
    }
}
