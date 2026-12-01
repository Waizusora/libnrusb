//! Backend-independent error taxonomy.

use core::fmt;

/// Stable error categories exposed by the USB core.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The requested operation or capability is not supported.
    NotSupported,
    /// The requested device is no longer present.
    NoDevice,
    /// The device or resource is already in use.
    Busy,
    /// The caller does not have the required operating-system permission.
    AccessDenied,
    /// The operation exceeded its deadline.
    Timeout,
    /// The operation was cancelled.
    Cancelled,
    /// The device rejected or stalled the request.
    Pipe,
    /// The requested resource or interface was not found.
    NotFound,
    /// The supplied argument or transfer parameters are invalid.
    InvalidParameter,
    /// A descriptor or protocol data structure is malformed.
    InvalidData,
    /// The operation could not be completed because of an I/O failure.
    Io,
    /// A backend or operating-system failure has no more specific mapping.
    Backend,
}

/// An error returned by the USB core or a backend.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct UsbError {
    kind: ErrorKind,
}

impl UsbError {
    /// Creates an error with the supplied stable category.
    #[must_use]
    pub const fn new(kind: ErrorKind) -> Self {
        Self { kind }
    }

    /// Returns the stable, backend-independent error category.
    #[must_use]
    pub const fn kind(self) -> ErrorKind {
        self.kind
    }
}

impl From<ErrorKind> for UsbError {
    fn from(kind: ErrorKind) -> Self {
        Self::new(kind)
    }
}

impl fmt::Display for UsbError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "USB operation failed: {:?}", self.kind)
    }
}

impl std::error::Error for UsbError {}

#[cfg(test)]
mod tests {
    use super::{ErrorKind, UsbError};

    #[test]
    fn error_preserves_its_category() {
        let error = UsbError::new(ErrorKind::NoDevice);
        assert_eq!(error.kind(), ErrorKind::NoDevice);
    }

    #[test]
    fn error_kind_converts_to_usb_error() {
        let error: UsbError = ErrorKind::Timeout.into();
        assert_eq!(error.kind(), ErrorKind::Timeout);
    }
}
