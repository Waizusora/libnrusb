//! Backend-independent foundations for libnrusb.
//!
//! This crate contains portable USB metadata, error types, and bounds-checked
//! descriptor parsing. Operating-system backends are added in later stages
//! after their ownership and concurrency contracts have been specified.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod configuration;
mod descriptor;
mod device;
mod error;
mod identity;
mod session;

pub use configuration::{
    parse_configuration_model, ConfigurationModel, ConfigurationModelError, Endpoint,
    EndpointTransferType, InterfaceAlternate,
};
pub use descriptor::{
    parse_configuration_descriptor, parse_device_descriptor, ConfigurationDescriptor,
    Descriptor, DescriptorError, DescriptorIter, CONFIGURATION_DESCRIPTOR_LENGTH,
    DESCRIPTOR_TYPE_CONFIGURATION, DESCRIPTOR_TYPE_DEVICE, DESCRIPTOR_TYPE_ENDPOINT,
    DESCRIPTOR_TYPE_INTERFACE, DEVICE_DESCRIPTOR_LENGTH,
};
pub use device::{DeviceDescriptor, DeviceInfo, DeviceSpeed};
pub use error::{ErrorKind, UsbError};
pub use identity::{BackendId, DeviceId};
pub use session::{SessionPhase, SessionState};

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
