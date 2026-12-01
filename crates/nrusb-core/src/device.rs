//! Backend-independent USB device metadata.

use crate::DeviceId;

/// USB bus speed reported by the backend.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum DeviceSpeed {
    /// Low speed (1.5 Mbit/s).
    Low,
    /// Full speed (12 Mbit/s).
    Full,
    /// High speed (480 Mbit/s).
    High,
    /// SuperSpeed (5 Gbit/s).
    Super,
    /// SuperSpeedPlus (10 Gbit/s or higher).
    SuperPlus,
    /// The backend cannot determine the negotiated speed.
    Unknown,
}

/// The standard fields from a USB device descriptor.
///
/// This type represents decoded metadata only. Raw descriptor parsing and
/// validation are implemented in a separate protocol layer.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DeviceDescriptor {
    /// USB vendor identifier.
    pub vendor_id: u16,
    /// USB product identifier.
    pub product_id: u16,
    /// Device release number as encoded in the descriptor.
    pub device_version: u16,
    /// Device class code.
    pub class_code: u8,
    /// Device subclass code.
    pub subclass_code: u8,
    /// Device protocol code.
    pub protocol_code: u8,
    /// Number of configurations advertised by the device descriptor.
    pub num_configurations: u8,
}

/// Metadata for a device observed during enumeration.
///
/// A device record is a snapshot. Its identity does not guarantee that the
/// physical device remains connected or can still be opened.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DeviceInfo {
    /// Opaque identity scoped to the discovering backend.
    pub id: DeviceId,
    /// Decoded standard device descriptor fields.
    pub descriptor: DeviceDescriptor,
    /// Negotiated bus speed, when known.
    pub speed: DeviceSpeed,
}

#[cfg(test)]
mod tests {
    use super::{DeviceDescriptor, DeviceInfo, DeviceSpeed};
    use crate::{BackendId, DeviceId};

    #[test]
    fn device_info_keeps_descriptor_and_identity() {
        let id = DeviceId::new(BackendId::new("test"), 1);
        let descriptor = DeviceDescriptor {
            vendor_id: 0x1234,
            product_id: 0x5678,
            device_version: 0x0100,
            class_code: 0,
            subclass_code: 0,
            protocol_code: 0,
            num_configurations: 1,
        };
        let info = DeviceInfo {
            id,
            descriptor,
            speed: DeviceSpeed::High,
        };
        assert_eq!(info.id, id);
        assert_eq!(info.descriptor.vendor_id, 0x1234);
        assert_eq!(info.speed, DeviceSpeed::High);
    }
}
