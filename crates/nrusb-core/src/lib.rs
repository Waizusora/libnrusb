//! Backend-independent foundations for libnrusb.
//!
//! This crate intentionally starts with a minimal surface. USB protocol types,
//! backend contracts, and resource lifecycle APIs will be added in reviewed
//! stages rather than exposing an unstable speculative API.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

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
