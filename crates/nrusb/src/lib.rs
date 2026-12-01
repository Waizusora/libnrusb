//! Native Rust USB library.
//!
//! The public API is intentionally minimal during the foundation stage.
//! Functionality will be exposed only after its ownership, error, and backend
//! semantics have been designed and tested.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

/// Version of the public `nrusb` crate.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Version of the backend-independent core crate.
pub const CORE_VERSION: &str = nrusb_core::VERSION;

#[cfg(test)]
mod tests {
    use super::{CORE_VERSION, VERSION};

    #[test]
    fn facade_and_core_versions_are_available() {
        assert!(!VERSION.is_empty());
        assert!(!CORE_VERSION.is_empty());
    }
}
