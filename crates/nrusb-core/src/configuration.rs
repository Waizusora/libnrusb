//! Validated USB configuration, interface alternate-setting, and endpoint model.
//!
//! Unknown and class-specific descriptors are preserved as borrowed views.
//! Speed-dependent endpoint constraints are deferred until bus speed is known.

use crate::{
    parse_configuration_descriptor, ConfigurationDescriptor, Descriptor, DescriptorError,
    DescriptorIter, DESCRIPTOR_TYPE_ENDPOINT, DESCRIPTOR_TYPE_INTERFACE,
};

const DESCRIPTOR_TYPE_CLASS_SPECIFIC_ENDPOINT: u8 = 0x25;
const DESCRIPTOR_TYPE_SUPERSPEED_ENDPOINT_COMPANION: u8 = 0x30;
const DESCRIPTOR_TYPE_SUPERSPEEDPLUS_ISOCHRONOUS_COMPANION: u8 = 0x31;

/// Transfer type encoded in the two least-significant bits of bmAttributes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum EndpointTransferType {
    /// Control transfer.
    Control,
    /// Isochronous transfer.
    Isochronous,
    /// Bulk transfer.
    Bulk,
    /// Interrupt transfer.
    Interrupt,
}

impl EndpointTransferType {
    /// Decodes the endpoint transfer type from bmAttributes.
    #[must_use]
    pub const fn from_attributes(attributes: u8) -> Self {
        match attributes & 0x03 {
            0 => Self::Control,
            1 => Self::Isochronous,
            2 => Self::Bulk,
            _ => Self::Interrupt,
        }
    }
}

/// Errors produced while building a validated configuration hierarchy.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum ConfigurationModelError {
    /// The underlying descriptor stream or configuration header is malformed.
    Descriptor(DescriptorError),
    /// An interface descriptor does not have its standard nine-byte length.
    InvalidInterfaceLength {
        /// Actual byte length of the malformed interface descriptor.
        actual: usize,
    },
    /// An endpoint descriptor does not have its standard seven-byte length.
    InvalidEndpointLength {
        /// Actual byte length of the malformed endpoint descriptor.
        actual: usize,
    },
    /// An endpoint descriptor appeared before any interface descriptor.
    EndpointWithoutInterface,
    /// An endpoint-associated descriptor appeared without a preceding endpoint.
    EndpointAssociatedDescriptorWithoutEndpoint,
    /// An interface number and alternate-setting pair was repeated.
    DuplicateAlternateSetting {
        /// Interface number containing the duplicate alternate setting.
        interface_number: u8,
        /// Alternate-setting number that appeared more than once.
        alternate_setting: u8,
    },
    /// An endpoint address was repeated within one alternate setting.
    DuplicateEndpointAddress {
        /// Endpoint address repeated within the same alternate setting.
        address: u8,
    },
    /// Reserved bits in the endpoint address were set.
    InvalidEndpointAddress {
        /// Endpoint address containing reserved bits.
        address: u8,
    },
    /// The endpoint packet-size field has zero payload or reserved high bits set.
    InvalidMaxPacketSize {
        /// Raw little-endian wMaxPacketSize value that failed validation.
        value: u16,
    },
    /// Endpoint number zero is reserved for the default control pipe.
    EndpointZeroInConfiguration,
    /// Actual endpoint count differs from bNumEndpoints.
    EndpointCountMismatch {
        /// Endpoint count declared by the interface descriptor.
        expected: u8,
        /// Number of endpoint descriptors actually parsed.
        actual: usize,
    },
    /// Distinct interface count differs from bNumInterfaces.
    InterfaceCountMismatch {
        /// Interface count declared by the configuration descriptor.
        expected: u8,
        /// Number of distinct interface numbers actually parsed.
        actual: usize,
    },
    /// An interface does not provide its mandatory alternate setting zero.
    MissingDefaultAlternateSetting {
        /// Interface number without alternate setting zero.
        interface_number: u8,
    },
}

impl From<DescriptorError> for ConfigurationModelError {
    fn from(error: DescriptorError) -> Self {
        Self::Descriptor(error)
    }
}

/// Decoded standard endpoint descriptor fields.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Endpoint<'a> {
    /// Endpoint address, including its direction bit.
    pub address: u8,
    /// Transfer type derived from bmAttributes.
    pub transfer_type: EndpointTransferType,
    /// Complete bmAttributes byte, preserving synchronization and usage bits.
    pub attributes: u8,
    /// Raw little-endian wMaxPacketSize value.
    pub max_packet_size: u16,
    /// Polling interval as encoded by the device.
    pub interval: u8,
    /// SuperSpeed endpoint companion descriptors associated with this endpoint.
    pub extra_descriptors: Vec<Descriptor<'a>>,
}

/// One interface alternate setting and its endpoint collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceAlternate<'a> {
    /// Interface number shared by all alternate settings of this interface.
    pub interface_number: u8,
    /// Alternate-setting number; zero is the default alternate setting.
    pub alternate_setting: u8,
    /// Interface class code.
    pub class_code: u8,
    /// Interface subclass code.
    pub subclass_code: u8,
    /// Interface protocol code.
    pub protocol_code: u8,
    /// Interface string descriptor index, or zero.
    pub string_index: u8,
    /// Endpoint count declared by the interface descriptor.
    pub declared_endpoint_count: u8,
    /// Validated endpoint descriptors belonging to this alternate setting.
    pub endpoints: Vec<Endpoint<'a>>,
    /// Unknown and class-specific descriptors associated with this setting.
    pub extra_descriptors: Vec<Descriptor<'a>>,
}

/// Validated configuration descriptor hierarchy.
///
/// Alternate settings remain in descriptor order. Each alternate owns its
/// endpoints, while unknown descriptors remain available to class drivers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigurationModel<'a> {
    /// Decoded standard configuration header.
    pub descriptor: ConfigurationDescriptor,
    /// Interface alternate settings in descriptor order.
    pub alternates: Vec<InterfaceAlternate<'a>>,
    /// Unknown descriptors occurring outside an interface.
    pub extra_descriptors: Vec<Descriptor<'a>>,
}

impl ConfigurationModel<'_> {
    /// Returns the number of distinct interface numbers in this configuration.
    #[must_use]
    pub fn interface_count(&self) -> usize {
        let mut seen = [false; 256];
        for alternate in &self.alternates {
            seen[usize::from(alternate.interface_number)] = true;
        }
        seen.into_iter().filter(|present| *present).count()
    }
}

/// Parses a complete configuration descriptor hierarchy.
///
/// Bytes after wTotalLength are ignored. The parser validates interface and
/// endpoint descriptor lengths, parent relationships, endpoint address bits,
/// duplicate alternate settings, endpoint counts, and interface counts.
/// Packet-size and interval rules that depend on USB speed are not guessed.
pub fn parse_configuration_model(
    bytes: &[u8],
) -> Result<ConfigurationModel<'_>, ConfigurationModelError> {
    let descriptor = parse_configuration_descriptor(bytes)?;
    let total_length = usize::from(descriptor.total_length);
    let header_length = usize::from(bytes[0]);
    let mut alternates: Vec<InterfaceAlternate<'_>> = Vec::new();
    let mut extra_descriptors = Vec::new();
    let mut seen_interfaces = [false; 256];

    for item in DescriptorIter::new(&bytes[header_length..total_length]) {
        let item = item?;
        match item.descriptor_type() {
            DESCRIPTOR_TYPE_INTERFACE => {
                if item.as_bytes().len() != 9 {
                    return Err(ConfigurationModelError::InvalidInterfaceLength {
                        actual: item.as_bytes().len(),
                    });
                }
                let raw = item.as_bytes();
                let interface_number = raw[2];
                let alternate_setting = raw[3];
                if alternates.iter().any(|existing| {
                    existing.interface_number == interface_number
                        && existing.alternate_setting == alternate_setting
                }) {
                    return Err(ConfigurationModelError::DuplicateAlternateSetting {
                        interface_number,
                        alternate_setting,
                    });
                }
                seen_interfaces[usize::from(interface_number)] = true;
                alternates.push(InterfaceAlternate {
                    interface_number,
                    alternate_setting,
                    class_code: raw[5],
                    subclass_code: raw[6],
                    protocol_code: raw[7],
                    string_index: raw[8],
                    declared_endpoint_count: raw[4],
                    endpoints: Vec::new(),
                    extra_descriptors: Vec::new(),
                });
            }
            DESCRIPTOR_TYPE_ENDPOINT => {
                if item.as_bytes().len() != 7 {
                    return Err(ConfigurationModelError::InvalidEndpointLength {
                        actual: item.as_bytes().len(),
                    });
                }
                let Some(parent) = alternates.last_mut() else {
                    return Err(ConfigurationModelError::EndpointWithoutInterface);
                };
                let raw = item.as_bytes();
                let address = raw[2];
                if address & 0x70 != 0 {
                    return Err(ConfigurationModelError::InvalidEndpointAddress { address });
                }
                if address & 0x0f == 0 {
                    return Err(ConfigurationModelError::EndpointZeroInConfiguration);
                }
                let max_packet_size = u16::from_le_bytes([raw[4], raw[5]]);
                if max_packet_size & 0xe000 != 0 || max_packet_size & 0x07ff == 0 {
                    return Err(ConfigurationModelError::InvalidMaxPacketSize {
                        value: max_packet_size,
                    });
                }
                if parent.endpoints.iter().any(|endpoint| endpoint.address == address) {
                    return Err(ConfigurationModelError::DuplicateEndpointAddress { address });
                }
                parent.endpoints.push(Endpoint {
                    address,
                    transfer_type: EndpointTransferType::from_attributes(raw[3]),
                    attributes: raw[3],
                    max_packet_size,
                    interval: raw[6],
                    extra_descriptors: Vec::new(),
                });
            }
            DESCRIPTOR_TYPE_CLASS_SPECIFIC_ENDPOINT
            | DESCRIPTOR_TYPE_SUPERSPEED_ENDPOINT_COMPANION
            | DESCRIPTOR_TYPE_SUPERSPEEDPLUS_ISOCHRONOUS_COMPANION => {
                let Some(parent) = alternates.last_mut() else {
                    return Err(
                        ConfigurationModelError::EndpointAssociatedDescriptorWithoutEndpoint,
                    );
                };
                let Some(endpoint) = parent.endpoints.last_mut() else {
                    return Err(
                        ConfigurationModelError::EndpointAssociatedDescriptorWithoutEndpoint,
                    );
                };
                endpoint.extra_descriptors.push(item);
            }
            _ => {
                if let Some(parent) = alternates.last_mut() {
                    parent.extra_descriptors.push(item);
                } else {
                    extra_descriptors.push(item);
                }
            }
        }
    }

    for alternate in &alternates {
        if usize::from(alternate.declared_endpoint_count) != alternate.endpoints.len() {
            return Err(ConfigurationModelError::EndpointCountMismatch {
                expected: alternate.declared_endpoint_count,
                actual: alternate.endpoints.len(),
            });
        }
    }

    for (number, present) in seen_interfaces.iter().enumerate() {
        if *present && !alternates.iter().any(|alternate| {
            usize::from(alternate.interface_number) == number && alternate.alternate_setting == 0
        }) {
            return Err(ConfigurationModelError::MissingDefaultAlternateSetting {
                interface_number: number as u8,
            });
        }
    }

    let actual_interfaces = seen_interfaces.into_iter().filter(|present| *present).count();
    if actual_interfaces != usize::from(descriptor.num_interfaces) {
        return Err(ConfigurationModelError::InterfaceCountMismatch {
            expected: descriptor.num_interfaces,
            actual: actual_interfaces,
        });
    }

    Ok(ConfigurationModel { descriptor, alternates, extra_descriptors })
}

#[cfg(test)]
mod tests {
    use super::{parse_configuration_model, ConfigurationModelError, EndpointTransferType};

    const CONFIGURATION: [u8; 25] = [
        9, 2, 25, 0, 1, 1, 0, 0x80, 50,
        9, 4, 0, 0, 1, 0xff, 0, 0, 0,
        7, 5, 0x81, 2, 64, 0, 0,
    ];

    #[test]
    fn parses_interface_and_bulk_endpoint() {
        let model = parse_configuration_model(&CONFIGURATION).unwrap();
        assert_eq!(model.interface_count(), 1);
        assert_eq!(model.alternates.len(), 1);
        assert_eq!(model.alternates[0].endpoints[0].address, 0x81);
        assert_eq!(model.alternates[0].endpoints[0].transfer_type, EndpointTransferType::Bulk);
        assert_eq!(model.alternates[0].endpoints[0].max_packet_size, 64);
    }

    #[test]
    fn accepts_multiple_alternate_settings() {
        let bytes = [
            9, 2, 41, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 1, 0xff, 0, 0, 0,
            7, 5, 0x81, 2, 64, 0, 0,
            9, 4, 0, 1, 1, 0xff, 0, 0, 0,
            7, 5, 0x81, 2, 64, 0, 0,
        ];
        let model = parse_configuration_model(&bytes).unwrap();
        assert_eq!(model.alternates.len(), 2);
        assert_eq!(model.alternates[0].alternate_setting, 0);
        assert_eq!(model.alternates[1].alternate_setting, 1);
    }

    #[test]
    fn rejects_endpoint_without_interface() {
        let bytes = [9, 2, 16, 0, 1, 1, 0, 0x80, 50, 7, 5, 0x81, 2, 64, 0, 0];
        assert_eq!(
            parse_configuration_model(&bytes),
            Err(ConfigurationModelError::EndpointWithoutInterface)
        );
    }

    #[test]
    fn rejects_duplicate_alternate_setting() {
        let bytes = [
            9, 2, 27, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 0, 0xff, 0, 0, 0,
            9, 4, 0, 0, 0, 0xff, 0, 0, 0,
        ];
        assert!(matches!(
            parse_configuration_model(&bytes),
            Err(ConfigurationModelError::DuplicateAlternateSetting { .. })
        ));
    }

    #[test]
    fn rejects_endpoint_zero_and_reserved_address_bits() {
        let endpoint_zero = [
            9, 2, 25, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 1, 0xff, 0, 0, 0,
            7, 5, 0x80, 2, 64, 0, 0,
        ];
        assert_eq!(
            parse_configuration_model(&endpoint_zero),
            Err(ConfigurationModelError::EndpointZeroInConfiguration)
        );
        let reserved = [
            9, 2, 25, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 1, 0xff, 0, 0, 0,
            7, 5, 0x91, 2, 64, 0, 0,
        ];
        assert!(matches!(
            parse_configuration_model(&reserved),
            Err(ConfigurationModelError::InvalidEndpointAddress { .. })
        ));
    }

    #[test]
    fn rejects_zero_payload_and_reserved_packet_size_bits() {
        let zero_payload = [
            9, 2, 25, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 1, 0xff, 0, 0, 0,
            7, 5, 0x81, 2, 0, 0, 0,
        ];
        assert!(matches!(
            parse_configuration_model(&zero_payload),
            Err(ConfigurationModelError::InvalidMaxPacketSize { .. })
        ));
        let reserved = [
            9, 2, 25, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 1, 0xff, 0, 0, 0,
            7, 5, 0x81, 2, 64, 0xe0, 0,
        ];
        assert!(matches!(
            parse_configuration_model(&reserved),
            Err(ConfigurationModelError::InvalidMaxPacketSize { .. })
        ));
    }

    #[test]
    fn rejects_duplicate_endpoint_address_within_alternate() {
        let bytes = [
            9, 2, 32, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 2, 0xff, 0, 0, 0,
            7, 5, 0x81, 2, 64, 0, 0,
            7, 5, 0x81, 2, 64, 0, 0,
        ];
        assert!(matches!(
            parse_configuration_model(&bytes),
            Err(ConfigurationModelError::DuplicateEndpointAddress { .. })
        ));
    }

    #[test]
    fn preserves_class_specific_descriptors() {
        let bytes = [
            9, 2, 28, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 1, 0xff, 0, 0, 0,
            3, 0x24, 0xaa,
            7, 5, 0x81, 2, 64, 0, 0,
        ];
        let model = parse_configuration_model(&bytes).unwrap();
        assert_eq!(model.alternates[0].extra_descriptors.len(), 1);
        assert_eq!(model.alternates[0].extra_descriptors[0].as_bytes(), &[3, 0x24, 0xaa]);
    }

    #[test]
    fn rejects_missing_default_alternate_setting() {
        let bytes = [
            9, 2, 18, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 1, 0, 0xff, 0, 0, 0,
        ];
        assert_eq!(
            parse_configuration_model(&bytes),
            Err(ConfigurationModelError::MissingDefaultAlternateSetting { interface_number: 0 })
        );
    }

    #[test]
    fn associates_superspeed_companion_with_its_endpoint() {
        let bytes = [
            9, 2, 31, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 1, 0xff, 0, 0, 0,
            7, 5, 0x81, 2, 0, 4, 0,
            6, 0x30, 0, 0, 0, 0,
        ];
        let model = parse_configuration_model(&bytes).unwrap();
        assert_eq!(model.alternates[0].endpoints[0].extra_descriptors.len(), 1);
        assert_eq!(model.alternates[0].endpoints[0].extra_descriptors[0].descriptor_type(), 0x30);
    }

    #[test]
    fn rejects_endpoint_associated_descriptor_without_endpoint() {
        let bytes = [
            9, 2, 21, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 0, 0xff, 0, 0, 0,
            3, 0x30, 0,
        ];
        assert_eq!(
            parse_configuration_model(&bytes),
            Err(ConfigurationModelError::EndpointAssociatedDescriptorWithoutEndpoint)
        );
    }

    #[test]
    fn rejects_endpoint_count_mismatch() {
        let bytes = [
            9, 2, 25, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 2, 0xff, 0, 0, 0,
            7, 5, 0x81, 2, 64, 0, 0,
        ];
        assert!(matches!(
            parse_configuration_model(&bytes),
            Err(ConfigurationModelError::EndpointCountMismatch { .. })
        ));
    }

    #[test]
    fn rejects_interface_count_mismatch() {
        let bytes = [
            9, 2, 18, 0, 2, 1, 0, 0x80, 50,
            9, 4, 0, 0, 0, 0xff, 0, 0, 0,
        ];
        assert!(matches!(
            parse_configuration_model(&bytes),
            Err(ConfigurationModelError::InterfaceCountMismatch { .. })
        ));
    }
}
