//! Bounds-checked parsing for standard USB descriptors.
//!
//! The parser operates on caller-provided byte slices and never performs
//! allocation. Unknown descriptor types are preserved as opaque byte slices.

/// Standard USB descriptor type for a device descriptor.
pub const DESCRIPTOR_TYPE_DEVICE: u8 = 0x01;
/// Standard USB descriptor type for a configuration descriptor.
pub const DESCRIPTOR_TYPE_CONFIGURATION: u8 = 0x02;
/// Standard USB descriptor type for an interface descriptor.
pub const DESCRIPTOR_TYPE_INTERFACE: u8 = 0x04;
/// Standard USB descriptor type for an endpoint descriptor.
pub const DESCRIPTOR_TYPE_ENDPOINT: u8 = 0x05;
/// Length in bytes of the standard USB device descriptor.
pub const DEVICE_DESCRIPTOR_LENGTH: usize = 18;
/// Minimum length in bytes of the standard USB configuration descriptor.
pub const CONFIGURATION_DESCRIPTOR_LENGTH: usize = 9;

/// A malformed descriptor stream or descriptor with invalid structure.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum DescriptorError {
    /// The descriptor stream ended with fewer than two header bytes.
    TruncatedHeader {
        /// Byte offset where the incomplete descriptor header begins.
        offset: usize,
    },
    /// A descriptor declared a length smaller than its two-byte header.
    InvalidLength {
        /// Byte offset of the descriptor with the invalid length.
        offset: usize,
        /// Length value declared by the descriptor.
        length: u8,
    },
    /// A descriptor declared more bytes than remain in the input.
    TruncatedDescriptor {
        /// Byte offset where the incomplete descriptor begins.
        offset: usize,
        /// Descriptor length declared by its header.
        length: usize,
        /// Number of bytes remaining in the input.
        remaining: usize,
    },
    /// The first descriptor was not the expected descriptor type.
    UnexpectedType {
        /// Descriptor type expected by the parser.
        expected: u8,
        /// Descriptor type found in the input.
        actual: u8,
    },
    /// A standard descriptor did not have its required exact/minimum length.
    InvalidStandardLength {
        /// Standard descriptor length required by the USB specification.
        expected: usize,
        /// Actual input or descriptor length.
        actual: usize,
    },
    /// The configuration's total length is smaller than its header length.
    InvalidTotalLength {
        /// Length of the standard configuration descriptor header.
        header_length: usize,
        /// Total length declared by wTotalLength.
        total_length: usize,
    },
    /// The configuration's total length exceeds the supplied byte slice.
    TruncatedConfiguration {
        /// Total configuration length declared by wTotalLength.
        total_length: usize,
        /// Number of configuration bytes supplied by the caller.
        available: usize,
    },
}

/// One descriptor borrowed directly from the original descriptor byte stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Descriptor<'a> {
    bytes: &'a [u8],
}

impl<'a> Descriptor<'a> {
    /// Returns the descriptor's declared length.
    #[must_use]
    pub const fn length(self) -> u8 {
        self.bytes[0]
    }

    /// Returns the descriptor type byte.
    #[must_use]
    pub const fn descriptor_type(self) -> u8 {
        self.bytes[1]
    }

    /// Returns the complete descriptor bytes, including its header.
    #[must_use]
    pub const fn as_bytes(self) -> &'a [u8] {
        self.bytes
    }

    /// Returns the descriptor payload, excluding the two-byte header.
    #[must_use]
    pub fn payload(self) -> &'a [u8] {
        &self.bytes[2..]
    }
}

/// Iterates over a concatenated USB descriptor stream.
///
/// Each descriptor is validated before it is yielded. After the first error,
/// the iterator is exhausted, preventing repeated errors at the same offset.
#[derive(Clone, Debug)]
pub struct DescriptorIter<'a> {
    bytes: &'a [u8],
    offset: usize,
    failed: bool,
}

impl<'a> DescriptorIter<'a> {
    /// Creates an iterator over a raw descriptor stream.
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            offset: 0,
            failed: false,
        }
    }

    /// Returns the byte offset at which the next descriptor will be read.
    #[must_use]
    pub const fn offset(&self) -> usize {
        self.offset
    }
}

impl<'a> Iterator for DescriptorIter<'a> {
    type Item = Result<Descriptor<'a>, DescriptorError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.offset == self.bytes.len() {
            return None;
        }

        let offset = self.offset;
        let remaining = self.bytes.len() - offset;
        if remaining < 2 {
            self.failed = true;
            return Some(Err(DescriptorError::TruncatedHeader { offset }));
        }

        let length = self.bytes[offset];
        if length < 2 {
            self.failed = true;
            return Some(Err(DescriptorError::InvalidLength { offset, length }));
        }

        let length_usize = usize::from(length);
        if length_usize > remaining {
            self.failed = true;
            return Some(Err(DescriptorError::TruncatedDescriptor {
                offset,
                length: length_usize,
                remaining,
            }));
        }

        self.offset += length_usize;
        Some(Ok(Descriptor {
            bytes: &self.bytes[offset..self.offset],
        }))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.failed || self.offset == self.bytes.len() {
            (0, Some(0))
        } else {
            (0, Some((self.bytes.len() - self.offset) / 2))
        }
    }
}

/// Decoded fields of the standard USB configuration descriptor.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ConfigurationDescriptor {
    /// Total length of this configuration descriptor and all subordinate
    /// interface, endpoint, and class-specific descriptors.
    pub total_length: u16,
    /// Number of interfaces in this configuration.
    pub num_interfaces: u8,
    /// Configuration value used by SET_CONFIGURATION.
    pub configuration_value: u8,
    /// Index of the configuration string descriptor, or zero.
    pub configuration_string_index: u8,
    /// Bitmap of configuration attributes.
    pub attributes: u8,
    /// Maximum bus-powered current in units of 2 mA for USB 2.0.
    pub max_power: u8,
}

/// Parses and validates the standard device descriptor.
///
/// The input must contain exactly one standard device descriptor of 18 bytes.
/// Multi-byte fields are decoded as little-endian, as required by USB.
pub fn parse_device_descriptor(bytes: &[u8]) -> Result<crate::DeviceDescriptor, DescriptorError> {
    let mut iter = DescriptorIter::new(bytes);
    let descriptor = iter.next().ok_or(DescriptorError::InvalidStandardLength {
        expected: DEVICE_DESCRIPTOR_LENGTH,
        actual: 0,
    })??;

    if descriptor.descriptor_type() != DESCRIPTOR_TYPE_DEVICE {
        return Err(DescriptorError::UnexpectedType {
            expected: DESCRIPTOR_TYPE_DEVICE,
            actual: descriptor.descriptor_type(),
        });
    }
    if usize::from(descriptor.length()) != DEVICE_DESCRIPTOR_LENGTH
        || bytes.len() != DEVICE_DESCRIPTOR_LENGTH
    {
        return Err(DescriptorError::InvalidStandardLength {
            expected: DEVICE_DESCRIPTOR_LENGTH,
            actual: bytes.len(),
        });
    }
    if iter.next().is_some() {
        return Err(DescriptorError::InvalidStandardLength {
            expected: DEVICE_DESCRIPTOR_LENGTH,
            actual: bytes.len(),
        });
    }

    let b = descriptor.as_bytes();
    Ok(crate::DeviceDescriptor {
        vendor_id: u16::from_le_bytes([b[8], b[9]]),
        product_id: u16::from_le_bytes([b[10], b[11]]),
        device_version: u16::from_le_bytes([b[12], b[13]]),
        class_code: b[4],
        subclass_code: b[5],
        protocol_code: b[6],
        num_configurations: b[17],
    })
}

/// Parses a configuration descriptor header and validates its full descriptor
/// stream up to `wTotalLength`.
///
/// Additional bytes after the configuration's declared total length are
/// ignored, allowing callers to pass a larger transfer buffer.
pub fn parse_configuration_descriptor(
    bytes: &[u8],
) -> Result<ConfigurationDescriptor, DescriptorError> {
    let mut iter = DescriptorIter::new(bytes);
    let descriptor = iter.next().ok_or(DescriptorError::InvalidStandardLength {
        expected: CONFIGURATION_DESCRIPTOR_LENGTH,
        actual: 0,
    })??;

    if descriptor.descriptor_type() != DESCRIPTOR_TYPE_CONFIGURATION {
        return Err(DescriptorError::UnexpectedType {
            expected: DESCRIPTOR_TYPE_CONFIGURATION,
            actual: descriptor.descriptor_type(),
        });
    }
    if usize::from(descriptor.length()) != CONFIGURATION_DESCRIPTOR_LENGTH {
        return Err(DescriptorError::InvalidStandardLength {
            expected: CONFIGURATION_DESCRIPTOR_LENGTH,
            actual: usize::from(descriptor.length()),
        });
    }

    let b = descriptor.as_bytes();
    let total_length = usize::from(u16::from_le_bytes([b[2], b[3]]));
    if total_length < usize::from(descriptor.length()) {
        return Err(DescriptorError::InvalidTotalLength {
            header_length: usize::from(descriptor.length()),
            total_length,
        });
    }
    if total_length > bytes.len() {
        return Err(DescriptorError::TruncatedConfiguration {
            total_length,
            available: bytes.len(),
        });
    }

    for item in DescriptorIter::new(&bytes[..total_length]) {
        item?;
    }

    Ok(ConfigurationDescriptor {
        total_length: total_length as u16,
        num_interfaces: b[4],
        configuration_value: b[5],
        configuration_string_index: b[6],
        attributes: b[7],
        max_power: b[8],
    })
}

#[cfg(test)]
mod tests {
    use super::{
        parse_configuration_descriptor, parse_device_descriptor, DescriptorError, DescriptorIter,
        DESCRIPTOR_TYPE_DEVICE,
    };

    const DEVICE: [u8; 18] = [
        18,
        DESCRIPTOR_TYPE_DEVICE,
        0x00,
        0x02,
        0,
        0,
        0,
        64,
        0x34,
        0x12,
        0x78,
        0x56,
        0x00,
        0x01,
        1,
        2,
        3,
        1,
    ];

    #[test]
    fn parses_device_descriptor_little_endian_fields() {
        let parsed = parse_device_descriptor(&DEVICE).unwrap();
        assert_eq!(parsed.vendor_id, 0x1234);
        assert_eq!(parsed.product_id, 0x5678);
        assert_eq!(parsed.device_version, 0x0100);
        assert_eq!(parsed.num_configurations, 1);
    }

    #[test]
    fn rejects_short_device_descriptor() {
        assert!(matches!(
            parse_device_descriptor(&DEVICE[..17]),
            Err(DescriptorError::InvalidStandardLength { .. })
        ));
    }

    #[test]
    fn rejects_wrong_device_descriptor_type() {
        let mut bytes = DEVICE;
        bytes[1] = 0x02;
        assert!(matches!(
            parse_device_descriptor(&bytes),
            Err(DescriptorError::UnexpectedType { .. })
        ));
    }

    #[test]
    fn rejects_zero_length_descriptor_without_looping() {
        let mut iter = DescriptorIter::new(&[0, 1, 2, 3]);
        assert!(matches!(
            iter.next(),
            Some(Err(DescriptorError::InvalidLength { .. }))
        ));
        assert!(iter.next().is_none());
    }

    #[test]
    fn rejects_truncated_descriptor() {
        let mut iter = DescriptorIter::new(&[4, 5, 0]);
        assert!(matches!(
            iter.next(),
            Some(Err(DescriptorError::TruncatedDescriptor { .. }))
        ));
    }

    #[test]
    fn rejects_trailing_single_byte() {
        let mut iter = DescriptorIter::new(&[2, 3, 0xaa]);
        assert!(iter.next().unwrap().is_ok());
        assert!(matches!(
            iter.next(),
            Some(Err(DescriptorError::TruncatedHeader { .. }))
        ));
    }

    #[test]
    fn parses_configuration_and_validates_subordinate_stream() {
        let bytes = [9, 2, 11, 0, 1, 1, 0, 0x80, 50, 2, 3];
        let parsed = parse_configuration_descriptor(&bytes).unwrap();
        assert_eq!(parsed.total_length, 11);
        assert_eq!(parsed.num_interfaces, 1);
        assert_eq!(parsed.max_power, 50);
    }

    #[test]
    fn rejects_nonstandard_configuration_header_length() {
        let bytes = [10, 2, 10, 0, 1, 1, 0, 0x80, 50, 0];
        assert!(matches!(
            parse_configuration_descriptor(&bytes),
            Err(DescriptorError::InvalidStandardLength { .. })
        ));
    }

    #[test]
    fn rejects_configuration_total_length_beyond_input() {
        let bytes = [9, 2, 20, 0, 1, 1, 0, 0x80, 50];
        assert!(matches!(
            parse_configuration_descriptor(&bytes),
            Err(DescriptorError::TruncatedConfiguration { .. })
        ));
    }

    #[test]
    fn rejects_malformed_subordinate_descriptor() {
        let bytes = [9, 2, 11, 0, 1, 1, 0, 0x80, 50, 0, 3];
        assert!(matches!(
            parse_configuration_descriptor(&bytes),
            Err(DescriptorError::InvalidLength { .. })
        ));
    }
}
