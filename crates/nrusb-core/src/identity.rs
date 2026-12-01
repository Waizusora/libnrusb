//! Stable identity primitives for enumerated USB devices.

/// Identifies the backend that discovered or owns a device.
///
/// The value is a static backend identifier, not a user-facing device name.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BackendId(&'static str);

impl BackendId {
    /// Creates a backend identifier.
    ///
    /// Backend identifiers should be stable, lowercase ASCII names such as
    /// `linux-usbfs` or `android-usb-host`.
    #[must_use]
    pub const fn new(value: &'static str) -> Self {
        Self(value)
    }

    /// Returns the backend identifier string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// An opaque device identity scoped to one backend.
///
/// The numeric component is deliberately opaque: backends may derive it from
/// native identifiers, but callers must not interpret it as a bus address,
/// port number, or persistent identity across reconnects.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DeviceId {
    backend: BackendId,
    opaque: u128,
}

impl DeviceId {
    /// Creates a device identity from a backend identifier and opaque token.
    #[must_use]
    pub const fn new(backend: BackendId, opaque: u128) -> Self {
        Self { backend, opaque }
    }

    /// Returns the backend that owns this identity.
    #[must_use]
    pub const fn backend(self) -> BackendId {
        self.backend
    }

    /// Returns the opaque backend-scoped token.
    ///
    /// This value is intended for internal routing and equality checks only.
    #[must_use]
    pub const fn opaque(self) -> u128 {
        self.opaque
    }
}

#[cfg(test)]
mod tests {
    use super::{BackendId, DeviceId};

    #[test]
    fn identity_includes_backend_scope() {
        let linux = DeviceId::new(BackendId::new("linux-usbfs"), 7);
        let android = DeviceId::new(BackendId::new("android-usb-host"), 7);
        assert_ne!(linux, android);
    }

    #[test]
    fn identity_is_copyable_and_hashable() {
        let id = DeviceId::new(BackendId::new("test"), 42);
        let copied = id;
        assert_eq!(id, copied);
        assert_eq!(id.opaque(), 42);
    }
}
