//! Safe USBFS control and interface operations over an owned device handle.
//!
//! The ioctl ABI definitions are private. Unsafe code is limited to the syscall
//! boundary; callers interact with validated Rust values and slices.

#![allow(unsafe_code)]

use std::io;
use std::mem::size_of;
use std::os::fd::AsRawFd;

use nrusb_core::{
    parse_configuration_model, parse_device_descriptor, ConfigurationModel, DeviceDescriptor,
    EndpointTransferType, ErrorKind, SessionPhase, UsbError, DEVICE_DESCRIPTOR_LENGTH,
};

use super::{ActiveEndpoint, LinuxDeviceHandle, UrbCompletion, UrbId};

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;
const USBDEVFS_TYPE: u32 = b'U' as u32;

const fn ioc(direction: u32, number: u32, size: usize) -> libc::c_ulong {
    ((direction << IOC_DIRSHIFT)
        | (USBDEVFS_TYPE << IOC_TYPESHIFT)
        | (number << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}

const fn ior<T>(number: u32) -> libc::c_ulong {
    ioc(IOC_READ, number, size_of::<T>())
}

const fn iowr<T>(number: u32) -> libc::c_ulong {
    ioc(IOC_READ | IOC_WRITE, number, size_of::<T>())
}

#[repr(C)]
struct UsbDevFsControlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut libc::c_void,
}

#[repr(C)]
struct UsbDevFsSetInterface {
    interface: libc::c_uint,
    alternate_setting: libc::c_uint,
}

#[repr(C)]
struct UsbDevFsBulkTransfer {
    endpoint: libc::c_uint,
    length: libc::c_uint,
    timeout: libc::c_uint,
    data: *mut libc::c_void,
}

const USBDEVFS_CONTROL: libc::c_ulong = iowr::<UsbDevFsControlTransfer>(0);
const USBDEVFS_BULK: libc::c_ulong = iowr::<UsbDevFsBulkTransfer>(2);
const USBDEVFS_SETINTERFACE: libc::c_ulong = ior::<UsbDevFsSetInterface>(4);
const USBDEVFS_SETCONFIGURATION: libc::c_ulong = ior::<libc::c_uint>(5);
const USBDEVFS_CLAIMINTERFACE: libc::c_ulong = ior::<libc::c_uint>(15);
const USBDEVFS_RELEASEINTERFACE: libc::c_ulong = ior::<libc::c_uint>(16);
const USBDEVFS_CLEAR_HALT: libc::c_ulong = ior::<libc::c_uint>(21);

/// USB device-to-host direction bit in bmRequestType.
pub const USB_DIRECTION_IN: u8 = 0x80;
/// Standard USB GET_DESCRIPTOR request code.
pub const USB_REQUEST_GET_DESCRIPTOR: u8 = 0x06;
/// Device descriptor type used by GET_DESCRIPTOR.
pub const USB_DESCRIPTOR_DEVICE: u8 = 0x01;
/// Configuration descriptor type used by GET_DESCRIPTOR.
pub const USB_DESCRIPTOR_CONFIGURATION: u8 = 0x02;

/// Setup fields for one synchronous USB control transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlRequest {
    /// bmRequestType, including direction, type, and recipient.
    pub request_type: u8,
    /// bRequest value.
    pub request: u8,
    /// Little-endian USB wValue represented as a host integer.
    pub value: u16,
    /// Little-endian USB wIndex represented as a host integer.
    pub index: u16,
    /// Expected data-stage length in bytes.
    pub length: u16,
}

impl ControlRequest {
    /// Creates a control request setup.
    #[must_use]
    pub const fn new(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Self {
        Self {
            request_type,
            request,
            value,
            index,
            length,
        }
    }
}

impl LinuxDeviceHandle {
    /// Prepares an owned asynchronous bulk or interrupt transfer.
    ///
    /// The endpoint is checked against the selected configuration when the
    /// transfer is submitted. The buffer remains owned by the handle queue
    /// until its completion is reaped or the USBFS file descriptor is closed.
    pub fn prepare_async_transfer(
        &self,
        endpoint_address: u8,
        transfer_type: EndpointTransferType,
        buffer: Vec<u8>,
    ) -> Result<UrbId, UsbError> {
        validate_endpoint_address(endpoint_address)?;
        self.urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?
            .prepare(endpoint_address, transfer_type, buffer)
    }

    /// Submits a prepared asynchronous transfer on a claimed interface.
    ///
    /// The endpoint address and transfer type must match the currently active
    /// alternate setting. Configuration and interface state changes are
    /// rejected while any prepared or submitted transfer remains queued.
    pub fn submit_async_transfer(&self, interface_number: u8, id: UrbId) -> Result<(), UsbError> {
        let state = self
            .session
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let endpoints = self
            .active_endpoints
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let endpoints = endpoints
            .as_deref()
            .ok_or_else(|| UsbError::new(ErrorKind::InvalidParameter))?;
        let mut queue = self
            .urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let request = queue.request_info(id)?;
        endpoint_transfer_with(
            &state,
            endpoints,
            interface_number,
            request.endpoint,
            request.transfer_type,
            || queue.submit(self._file.as_raw_fd(), id).map(|()| 0),
        )?;
        Ok(())
    }

    /// Discards a transfer that has not yet been submitted.
    ///
    /// This is the terminal cleanup path for a prepared request that the
    /// caller decides not to submit.
    pub fn discard_prepared_async_transfer(&self, id: UrbId) -> Result<(), UsbError> {
        self.urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?
            .discard_prepared(id)
    }

    /// Requests cancellation of a submitted transfer.
    ///
    /// Cancellation is not completion: the caller must continue reaping until
    /// the URB is returned. A failed discard does not release its buffer.
    pub fn cancel_async_transfer(&self, id: UrbId) -> Result<(), UsbError> {
        self.urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?
            .cancel(self._file.as_raw_fd(), id)
    }

    /// Reaps one asynchronous completion without blocking.
    ///
    /// Returns None when no completion is ready. A returned completion owns
    /// the transfer buffer and is the only successful terminal retirement.
    pub fn reap_async_transfer(&self) -> Result<Option<UrbCompletion>, UsbError> {
        self.urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?
            .reap_nonblocking(self._file.as_raw_fd())
    }

    /// Executes a synchronous USB control transfer.
    ///
    /// The buffer length must equal wLength. For IN requests, returned bytes
    /// are written into the buffer. For OUT requests, the buffer supplies the
    /// data stage. The return value is the actual number of transferred bytes;
    /// short control transfers are reported rather than silently padded.
    ///
    /// Operations on a handle are serialized with configuration and interface
    /// state transitions. The timeout is passed to USBFS unchanged.
    pub fn control_transfer(
        &self,
        request: ControlRequest,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> Result<usize, UsbError> {
        if data.len() != usize::from(request.length) {
            return Err(UsbError::new(ErrorKind::InvalidParameter));
        }
        let _state = self
            .session
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let _queue = if is_configuration_transition_request(request) {
            let queue = self
                .urb_queue
                .lock()
                .map_err(|_| UsbError::new(ErrorKind::Backend))?;
            if queue.pending_count() != 0 {
                return Err(UsbError::new(ErrorKind::Busy));
            }
            Some(queue)
        } else {
            None
        };
        self.control_transfer_locked(request, data, timeout_ms)
    }

    fn control_transfer_locked(
        &self,
        request: ControlRequest,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> Result<usize, UsbError> {
        if data.len() != usize::from(request.length) {
            return Err(UsbError::new(ErrorKind::InvalidParameter));
        }
        let mut transfer = UsbDevFsControlTransfer {
            request_type: request.request_type,
            request: request.request,
            value: request.value,
            index: request.index,
            length: request.length,
            timeout: timeout_ms,
            data: if data.is_empty() {
                std::ptr::null_mut()
            } else {
                data.as_mut_ptr().cast()
            },
        };
        // SAFETY: self._file is an owned, live USBFS descriptor. transfer has
        // the kernel UAPI repr(C) layout, and data remains exclusively borrowed
        // and valid for the complete synchronous ioctl call.
        let result = unsafe {
            libc::ioctl(
                self._file.as_raw_fd(),
                USBDEVFS_CONTROL,
                (&mut transfer as *mut UsbDevFsControlTransfer).cast::<libc::c_void>(),
            )
        };
        ioctl_result(result, data.len())
    }

    /// Retrieves and parses the device descriptor from the physical device.
    ///
    /// This issues the standard device-recipient GET_DESCRIPTOR request over
    /// the default control pipe; it does not reuse the sysfs enumeration copy.
    pub fn read_device_descriptor(&self, timeout_ms: u32) -> Result<DeviceDescriptor, UsbError> {
        let mut bytes = [0_u8; DEVICE_DESCRIPTOR_LENGTH];
        let request = ControlRequest::new(
            USB_DIRECTION_IN,
            USB_REQUEST_GET_DESCRIPTOR,
            u16::from(USB_DESCRIPTOR_DEVICE) << 8,
            0,
            DEVICE_DESCRIPTOR_LENGTH as u16,
        );
        let transferred = self.control_transfer(request, &mut bytes, timeout_ms)?;
        if transferred != bytes.len() {
            return Err(UsbError::new(ErrorKind::InvalidData));
        }
        parse_device_descriptor(&bytes).map_err(|_| UsbError::new(ErrorKind::InvalidData))
    }

    /// Verifies that the live device descriptor still matches the enumeration snapshot.
    ///
    /// A mismatch indicates that the device node no longer represents the
    /// observed device or that descriptor data changed unexpectedly.
    pub fn verify_device_descriptor(&self, timeout_ms: u32) -> Result<(), UsbError> {
        let descriptor = self.read_device_descriptor(timeout_ms)?;
        verify_device_descriptor_match(self.info.descriptor, descriptor)
    }

    /// Reads and validates one complete configuration descriptor from the device.
    ///
    /// The method first fetches the nine-byte configuration header, obtains
    /// the total length, then fetches the complete descriptor stream. Both
    /// transfers are serialized under the handle lock. The configuration
    /// index must be less than the number of configurations from the
    /// enumeration snapshot. The returned bytes are validated as a complete
    /// interface and endpoint hierarchy before they are exposed to the caller.
    pub fn read_configuration_descriptor(
        &self,
        descriptor_index: u8,
        timeout_ms: u32,
    ) -> Result<Vec<u8>, UsbError> {
        let _state = self
            .session
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        read_configuration_descriptor_with(
            descriptor_index,
            self.info.descriptor.num_configurations,
            |request, data| self.control_transfer_locked(request, data, timeout_ms),
        )
    }

    /// Selects a configuration and commits local state only after USBFS succeeds.
    pub fn set_configuration(&self, model: &ConfigurationModel<'_>) -> Result<(), UsbError> {
        let mut state = self
            .session
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let mut active_endpoints = self
            .active_endpoints
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let queue = self
            .urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        if queue.pending_count() != 0 {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let mut candidate = state.clone();
        candidate.set_configuration(model)?;
        let endpoints = endpoint_bindings(model);
        let mut value = libc::c_uint::from(model.descriptor.configuration_value);
        ioctl_with_pointer(
            self._file.as_raw_fd(),
            USBDEVFS_SETCONFIGURATION,
            &mut value,
        )?;
        *active_endpoints = Some(endpoints);
        *state = candidate;
        Ok(())
    }

    /// Clears the active configuration and commits only after USBFS succeeds.
    pub fn clear_configuration(&self) -> Result<(), UsbError> {
        let mut state = self
            .session
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let mut active_endpoints = self
            .active_endpoints
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let queue = self
            .urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        if queue.pending_count() != 0 {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let mut candidate = state.clone();
        candidate.clear_configuration()?;
        let mut value: libc::c_uint = 0;
        ioctl_with_pointer(
            self._file.as_raw_fd(),
            USBDEVFS_SETCONFIGURATION,
            &mut value,
        )?;
        *active_endpoints = None;
        *state = candidate;
        Ok(())
    }

    /// Claims an interface without detaching a kernel driver.
    pub fn claim_interface(
        &self,
        model: &ConfigurationModel<'_>,
        interface_number: u8,
    ) -> Result<(), UsbError> {
        let mut state = self
            .session
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let _queue = self
            .urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        if _queue.pending_count() != 0 {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let mut candidate = state.clone();
        candidate.claim_interface(model, interface_number)?;
        let mut number = libc::c_uint::from(interface_number);
        ioctl_with_pointer(self._file.as_raw_fd(), USBDEVFS_CLAIMINTERFACE, &mut number)?;
        *state = candidate;
        Ok(())
    }

    /// Selects an alternate setting on an interface claimed by this handle.
    pub fn set_alternate_setting(
        &self,
        model: &ConfigurationModel<'_>,
        interface_number: u8,
        alternate_setting: u8,
    ) -> Result<(), UsbError> {
        let mut state = self
            .session
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let _queue = self
            .urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        if _queue.pending_count() != 0 {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let mut candidate = state.clone();
        candidate.set_alternate_setting(model, interface_number, alternate_setting)?;
        let mut setting = UsbDevFsSetInterface {
            interface: libc::c_uint::from(interface_number),
            alternate_setting: libc::c_uint::from(alternate_setting),
        };
        ioctl_with_pointer(self._file.as_raw_fd(), USBDEVFS_SETINTERFACE, &mut setting)?;
        *state = candidate;
        Ok(())
    }

    /// Releases an interface and retains the claim record if USBFS fails.
    pub fn release_interface(&self, interface_number: u8) -> Result<(), UsbError> {
        let mut state = self
            .session
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        let _queue = self
            .urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        if _queue.pending_count() != 0 {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let mut candidate = state.clone();
        candidate.release_interface(interface_number)?;
        let mut number = libc::c_uint::from(interface_number);
        ioctl_with_pointer(
            self._file.as_raw_fd(),
            USBDEVFS_RELEASEINTERFACE,
            &mut number,
        )?;
        *state = candidate;
        Ok(())
    }

    /// Executes a synchronous bulk endpoint transfer.
    ///
    /// The endpoint must belong to the selected configuration's currently
    /// selected alternate setting on an interface claimed by this handle.
    /// The endpoint address bit 7 selects direction: IN writes into data and
    /// OUT reads from data. Short transfers are valid and the actual byte
    /// count is returned. A zero timeout is passed to USBFS as no timeout.
    pub fn bulk_transfer(
        &self,
        interface_number: u8,
        endpoint_address: u8,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> Result<usize, UsbError> {
        self.endpoint_transfer(
            interface_number,
            endpoint_address,
            EndpointTransferType::Bulk,
            data,
            timeout_ms,
        )
    }

    /// Executes a synchronous interrupt endpoint transfer.
    ///
    /// Linux USBFS uses USBDEVFS_BULK for both bulk and interrupt endpoint
    /// I/O; the endpoint descriptor determines the transfer type. The endpoint
    /// must belong to the selected alternate setting of a claimed interface.
    /// Direction is encoded in the endpoint address. Short transfers are
    /// valid and the actual byte count is returned.
    pub fn interrupt_transfer(
        &self,
        interface_number: u8,
        endpoint_address: u8,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> Result<usize, UsbError> {
        self.endpoint_transfer(
            interface_number,
            endpoint_address,
            EndpointTransferType::Interrupt,
            data,
            timeout_ms,
        )
    }

    fn endpoint_transfer(
        &self,
        interface_number: u8,
        endpoint_address: u8,
        expected_type: EndpointTransferType,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> Result<usize, UsbError> {
        endpoint_transfer_locked(
            &self.session,
            &self.active_endpoints,
            interface_number,
            endpoint_address,
            expected_type,
            || usbfs_bulk_transfer(self._file.as_raw_fd(), endpoint_address, data, timeout_ms),
        )
    }

    /// Clears a stalled bulk or interrupt endpoint and resets its data toggle.
    ///
    /// The endpoint must belong to the selected alternate setting of the
    /// specified interface, and that interface must be claimed by this handle.
    /// This uses USBDEVFS_CLEAR_HALT rather than a control request so the
    /// kernel's endpoint-toggle bookkeeping remains synchronized.
    pub fn clear_halt(&self, interface_number: u8, endpoint_address: u8) -> Result<(), UsbError> {
        endpoint_operation_locked(
            &self.session,
            &self.active_endpoints,
            interface_number,
            endpoint_address,
            || usbfs_clear_halt(self._file.as_raw_fd(), endpoint_address),
        )
    }

    /// Returns the number of interfaces currently claimed by this handle.
    pub fn claimed_interface_count(&self) -> Result<usize, UsbError> {
        self.session
            .lock()
            .map(|state| state.claimed_interface_count())
            .map_err(|_| UsbError::new(ErrorKind::Backend))
    }

    /// Returns the currently selected configuration value.
    pub fn active_configuration(&self) -> Result<Option<u8>, UsbError> {
        self.session
            .lock()
            .map(|state| state.active_configuration())
            .map_err(|_| UsbError::new(ErrorKind::Backend))
    }
}

fn is_configuration_transition_request(request: ControlRequest) -> bool {
    let request_type = request.request_type;
    let standard = request_type & 0x60 == 0;
    let device_or_interface = matches!(request_type & 0x1f, 0 | 1);
    let output = request_type & 0x80 == 0;
    standard && output && device_or_interface && matches!(request.request, 9 | 11)
}

fn endpoint_bindings(model: &ConfigurationModel<'_>) -> Vec<ActiveEndpoint> {
    model
        .alternates
        .iter()
        .flat_map(|alternate| {
            alternate.endpoints.iter().map(|endpoint| ActiveEndpoint {
                interface_number: alternate.interface_number,
                alternate_setting: alternate.alternate_setting,
                address: endpoint.address,
                transfer_type: endpoint.transfer_type,
            })
        })
        .collect()
}

fn endpoint_transfer_locked<F>(
    session: &std::sync::Mutex<nrusb_core::SessionState>,
    active_endpoints: &std::sync::Mutex<Option<Vec<ActiveEndpoint>>>,
    interface_number: u8,
    endpoint_address: u8,
    expected_type: EndpointTransferType,
    transfer: F,
) -> Result<usize, UsbError>
where
    F: FnOnce() -> Result<usize, UsbError>,
{
    let state = session
        .lock()
        .map_err(|_| UsbError::new(ErrorKind::Backend))?;
    let endpoints = active_endpoints
        .lock()
        .map_err(|_| UsbError::new(ErrorKind::Backend))?;
    let active_endpoints = endpoints
        .as_deref()
        .ok_or_else(|| UsbError::new(ErrorKind::InvalidParameter))?;
    endpoint_transfer_with(
        &state,
        active_endpoints,
        interface_number,
        endpoint_address,
        expected_type,
        transfer,
    )
}

fn endpoint_operation_locked<F>(
    session: &std::sync::Mutex<nrusb_core::SessionState>,
    active_endpoints: &std::sync::Mutex<Option<Vec<ActiveEndpoint>>>,
    interface_number: u8,
    endpoint_address: u8,
    operation: F,
) -> Result<(), UsbError>
where
    F: FnOnce() -> Result<(), UsbError>,
{
    let state = session
        .lock()
        .map_err(|_| UsbError::new(ErrorKind::Backend))?;
    let endpoints = active_endpoints
        .lock()
        .map_err(|_| UsbError::new(ErrorKind::Backend))?;
    let endpoints = endpoints
        .as_deref()
        .ok_or_else(|| UsbError::new(ErrorKind::InvalidParameter))?;
    endpoint_operation_with(
        &state,
        endpoints,
        interface_number,
        endpoint_address,
        operation,
    )
}

fn endpoint_operation_with<F>(
    state: &nrusb_core::SessionState,
    endpoints: &[ActiveEndpoint],
    interface_number: u8,
    endpoint_address: u8,
    operation: F,
) -> Result<(), UsbError>
where
    F: FnOnce() -> Result<(), UsbError>,
{
    let active_alternate = match state.phase() {
        SessionPhase::Open => state
            .active_alternate_setting(interface_number)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?,
        SessionPhase::Disconnected => return Err(UsbError::new(ErrorKind::NoDevice)),
        SessionPhase::Closing | SessionPhase::Closed => {
            return Err(UsbError::new(ErrorKind::Busy));
        }
    };
    validate_endpoint_address(endpoint_address)?;
    let endpoint = endpoints
        .iter()
        .find(|endpoint| {
            endpoint.interface_number == interface_number
                && endpoint.alternate_setting == active_alternate
                && endpoint.address == endpoint_address
        })
        .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
    if !matches!(
        endpoint.transfer_type,
        EndpointTransferType::Bulk | EndpointTransferType::Interrupt
    ) {
        return Err(UsbError::new(ErrorKind::InvalidParameter));
    }
    operation()
}

fn endpoint_transfer_with<F>(
    state: &nrusb_core::SessionState,
    endpoints: &[ActiveEndpoint],
    interface_number: u8,
    endpoint_address: u8,
    expected_type: EndpointTransferType,
    transfer: F,
) -> Result<usize, UsbError>
where
    F: FnOnce() -> Result<usize, UsbError>,
{
    let active_alternate = match state.phase() {
        SessionPhase::Open => state
            .active_alternate_setting(interface_number)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?,
        SessionPhase::Disconnected => return Err(UsbError::new(ErrorKind::NoDevice)),
        SessionPhase::Closing | SessionPhase::Closed => {
            return Err(UsbError::new(ErrorKind::Busy));
        }
    };
    validate_endpoint(
        endpoints,
        interface_number,
        active_alternate,
        endpoint_address,
        expected_type,
    )?;
    transfer()
}

fn validate_endpoint_address(endpoint_address: u8) -> Result<(), UsbError> {
    if endpoint_address & 0x70 != 0 || endpoint_address & 0x0f == 0 {
        return Err(UsbError::new(ErrorKind::InvalidParameter));
    }
    Ok(())
}

fn validate_endpoint(
    endpoints: &[ActiveEndpoint],
    interface_number: u8,
    alternate_setting: u8,
    endpoint_address: u8,
    expected_type: EndpointTransferType,
) -> Result<(), UsbError> {
    validate_endpoint_address(endpoint_address)?;
    let endpoint = endpoints
        .iter()
        .find(|endpoint| {
            endpoint.interface_number == interface_number
                && endpoint.alternate_setting == alternate_setting
                && endpoint.address == endpoint_address
        })
        .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
    if endpoint.transfer_type != expected_type {
        return Err(UsbError::new(ErrorKind::InvalidParameter));
    }
    Ok(())
}

fn usbfs_bulk_transfer(
    fd: libc::c_int,
    endpoint_address: u8,
    data: &mut [u8],
    timeout_ms: u32,
) -> Result<usize, UsbError> {
    usbfs_bulk_transfer_with(endpoint_address, data, timeout_ms, |transfer| {
        // SAFETY: the fd is owned by the live handle. The repr(C) transfer
        // structure matches the USBFS UAPI, and its data pointer remains valid
        // for the complete synchronous ioctl.
        let result = unsafe {
            libc::ioctl(
                fd,
                USBDEVFS_BULK,
                (transfer as *mut UsbDevFsBulkTransfer).cast::<libc::c_void>(),
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            usize::try_from(result).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "USBFS returned a negative length",
                )
            })
        }
    })
}

fn usbfs_bulk_transfer_with<F>(
    endpoint_address: u8,
    data: &mut [u8],
    timeout_ms: u32,
    ioctl: F,
) -> Result<usize, UsbError>
where
    F: FnOnce(&mut UsbDevFsBulkTransfer) -> io::Result<usize>,
{
    let length = validate_transfer_length(data.len())?;
    let mut transfer = UsbDevFsBulkTransfer {
        endpoint: libc::c_uint::from(endpoint_address),
        length,
        timeout: timeout_ms,
        data: if data.is_empty() {
            std::ptr::null_mut()
        } else {
            data.as_mut_ptr().cast()
        },
    };
    let transferred = ioctl(&mut transfer).map_err(map_errno)?;
    if transferred > data.len() {
        return Err(UsbError::new(ErrorKind::InvalidData));
    }
    Ok(transferred)
}

fn validate_transfer_length(length: usize) -> Result<libc::c_uint, UsbError> {
    libc::c_uint::try_from(length).map_err(|_| UsbError::new(ErrorKind::InvalidParameter))
}

fn usbfs_clear_halt(fd: libc::c_int, endpoint_address: u8) -> Result<(), UsbError> {
    usbfs_clear_halt_with(endpoint_address, |endpoint| {
        // SAFETY: endpoint is a valid pointer to the unsigned-int argument
        // required by USBDEVFS_CLEAR_HALT for the duration of the ioctl.
        let result = unsafe {
            libc::ioctl(
                fd,
                USBDEVFS_CLEAR_HALT,
                (endpoint as *mut libc::c_uint).cast::<libc::c_void>(),
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
}

fn usbfs_clear_halt_with<F>(endpoint_address: u8, ioctl: F) -> Result<(), UsbError>
where
    F: FnOnce(&mut libc::c_uint) -> io::Result<()>,
{
    validate_endpoint_address(endpoint_address)?;
    let mut endpoint = libc::c_uint::from(endpoint_address);
    ioctl(&mut endpoint).map_err(map_errno)
}

fn verify_device_descriptor_match(
    expected: DeviceDescriptor,
    actual: DeviceDescriptor,
) -> Result<(), UsbError> {
    if expected == actual {
        Ok(())
    } else {
        Err(UsbError::new(ErrorKind::InvalidData))
    }
}

fn read_configuration_descriptor_with<F>(
    descriptor_index: u8,
    num_configurations: u8,
    mut transfer: F,
) -> Result<Vec<u8>, UsbError>
where
    F: FnMut(ControlRequest, &mut [u8]) -> Result<usize, UsbError>,
{
    if descriptor_index >= num_configurations {
        return Err(UsbError::new(ErrorKind::InvalidParameter));
    }

    let request = ControlRequest::new(
        USB_DIRECTION_IN,
        USB_REQUEST_GET_DESCRIPTOR,
        (u16::from(USB_DESCRIPTOR_CONFIGURATION) << 8) | u16::from(descriptor_index),
        0,
        9,
    );
    let mut header = [0_u8; 9];
    let header_length = transfer(request, &mut header)?;
    if header_length != header.len() || header[0] != 9 || header[1] != USB_DESCRIPTOR_CONFIGURATION
    {
        return Err(UsbError::new(ErrorKind::InvalidData));
    }

    let total_length = usize::from(u16::from_le_bytes([header[2], header[3]]));
    if total_length < header.len() {
        return Err(UsbError::new(ErrorKind::InvalidData));
    }

    let bytes = if total_length == header.len() {
        header.to_vec()
    } else {
        let request = ControlRequest::new(
            USB_DIRECTION_IN,
            USB_REQUEST_GET_DESCRIPTOR,
            (u16::from(USB_DESCRIPTOR_CONFIGURATION) << 8) | u16::from(descriptor_index),
            0,
            total_length as u16,
        );
        let mut bytes = vec![0_u8; total_length];
        let actual = transfer(request, &mut bytes)?;
        if actual != total_length {
            return Err(UsbError::new(ErrorKind::InvalidData));
        }
        bytes
    };

    parse_configuration_model(&bytes).map_err(|_| UsbError::new(ErrorKind::InvalidData))?;
    Ok(bytes)
}

fn ioctl_with_pointer<T>(
    fd: libc::c_int,
    request: libc::c_ulong,
    argument: &mut T,
) -> Result<(), UsbError> {
    // SAFETY: the pointer is valid and properly aligned for T for the duration
    // of the synchronous ioctl. The request code encodes the matching UAPI size.
    let result = unsafe { libc::ioctl(fd, request, (argument as *mut T).cast::<libc::c_void>()) };
    ioctl_result(result, 0).map(|_| ())
}

fn ioctl_result(result: libc::c_int, maximum: usize) -> Result<usize, UsbError> {
    if result < 0 {
        return Err(map_errno(io::Error::last_os_error()));
    }
    let transferred = usize::try_from(result).map_err(|_| UsbError::new(ErrorKind::InvalidData))?;
    if transferred > maximum {
        return Err(UsbError::new(ErrorKind::InvalidData));
    }
    Ok(transferred)
}

fn map_errno(error: io::Error) -> UsbError {
    let kind = match error.raw_os_error() {
        Some(libc::ENODEV) | Some(libc::ESHUTDOWN) => ErrorKind::NoDevice,
        Some(libc::EACCES) | Some(libc::EPERM) => ErrorKind::AccessDenied,
        Some(libc::EBUSY) => ErrorKind::Busy,
        Some(libc::ETIMEDOUT) => ErrorKind::Timeout,
        Some(libc::EPIPE) => ErrorKind::Pipe,
        Some(libc::EINVAL) => ErrorKind::InvalidParameter,
        Some(libc::ENOTTY) | Some(libc::EOPNOTSUPP) => ErrorKind::NotSupported,
        _ => match error.kind() {
            io::ErrorKind::PermissionDenied => ErrorKind::AccessDenied,
            io::ErrorKind::NotFound => ErrorKind::NoDevice,
            io::ErrorKind::WouldBlock => ErrorKind::Busy,
            io::ErrorKind::TimedOut => ErrorKind::Timeout,
            io::ErrorKind::InvalidInput => ErrorKind::InvalidParameter,
            _ => ErrorKind::Io,
        },
    };
    UsbError::new(kind)
}

#[cfg(test)]
mod tests {
    use super::{
        endpoint_operation_locked, endpoint_operation_with, endpoint_transfer_locked,
        endpoint_transfer_with, ioctl_result, map_errno, read_configuration_descriptor_with,
        usbfs_bulk_transfer_with, usbfs_clear_halt_with, validate_endpoint,
        validate_transfer_length, verify_device_descriptor_match, ActiveEndpoint, ControlRequest,
        LinuxDeviceHandle, USBDEVFS_CLEAR_HALT, USB_DESCRIPTOR_CONFIGURATION,
        USB_DESCRIPTOR_DEVICE, USB_DIRECTION_IN,
    };
    use nrusb_core::{EndpointTransferType, ErrorKind, SessionState};
    use std::io;

    fn endpoint(
        interface: u8,
        alternate: u8,
        address: u8,
        transfer_type: EndpointTransferType,
    ) -> ActiveEndpoint {
        ActiveEndpoint {
            interface_number: interface,
            alternate_setting: alternate,
            address,
            transfer_type,
        }
    }

    #[test]
    fn validates_bulk_endpoint_and_preserves_direction_bit() {
        let endpoints = [
            endpoint(0, 0, 0x81, EndpointTransferType::Bulk),
            endpoint(0, 0, 0x02, EndpointTransferType::Bulk),
        ];
        assert_eq!(
            validate_endpoint(&endpoints, 0, 0, 0x81, EndpointTransferType::Bulk),
            Ok(())
        );
        assert_eq!(
            validate_endpoint(&endpoints, 0, 0, 0x02, EndpointTransferType::Bulk),
            Ok(())
        );
        assert_eq!(
            validate_endpoint(&endpoints, 0, 0, 0x01, EndpointTransferType::Bulk),
            Err(nrusb_core::UsbError::new(ErrorKind::NotFound))
        );
    }

    #[test]
    fn validates_interrupt_endpoint_only_for_interrupt_operation() {
        let endpoints = [endpoint(2, 1, 0x83, EndpointTransferType::Interrupt)];
        assert_eq!(
            validate_endpoint(&endpoints, 2, 1, 0x83, EndpointTransferType::Interrupt),
            Ok(())
        );
        assert_eq!(
            validate_endpoint(&endpoints, 2, 1, 0x83, EndpointTransferType::Bulk)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidParameter
        );
    }

    #[test]
    fn rejects_endpoint_from_unselected_alternate_or_interface() {
        let endpoints = [endpoint(1, 0, 0x81, EndpointTransferType::Bulk)];
        assert_eq!(
            validate_endpoint(&endpoints, 1, 1, 0x81, EndpointTransferType::Bulk)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            validate_endpoint(&endpoints, 0, 0, 0x81, EndpointTransferType::Bulk)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn rejects_endpoint_zero_and_reserved_address_bits() {
        let endpoints = [endpoint(0, 0, 0x81, EndpointTransferType::Bulk)];
        assert_eq!(
            validate_endpoint(&endpoints, 0, 0, 0x80, EndpointTransferType::Bulk)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidParameter
        );
        assert_eq!(
            validate_endpoint(&endpoints, 0, 0, 0x91, EndpointTransferType::Bulk)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidParameter
        );
    }

    #[test]
    fn accepts_zero_length_and_reports_short_transfer_count() {
        assert_eq!(ioctl_result(0, 0), Ok(0));
        assert_eq!(ioctl_result(7, 64), Ok(7));
        assert_eq!(
            ioctl_result(65, 64).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn injected_bulk_ioctl_receives_uapi_fields_and_returns_short_count() {
        let mut data = [0_u8; 16];
        let transferred = usbfs_bulk_transfer_with(0x81, &mut data, 250, |request| {
            assert_eq!(request.endpoint, 0x81);
            assert_eq!(request.length, 16);
            assert_eq!(request.timeout, 250);
            assert!(!request.data.is_null());
            // SAFETY: the transfer helper points to the exclusively borrowed
            // test buffer for the duration of this injected synchronous call.
            unsafe {
                std::ptr::copy_nonoverlapping([1_u8, 2, 3, 4].as_ptr(), request.data.cast(), 4);
            }
            Ok(4)
        })
        .unwrap();

        assert_eq!(transferred, 4);
        assert_eq!(&data[..4], &[1, 2, 3, 4]);
        assert_eq!(&data[4..], &[0; 12]);
    }

    #[test]
    fn injected_bulk_ioctl_accepts_zero_length_buffer() {
        let mut data = [];
        let transferred = usbfs_bulk_transfer_with(0x02, &mut data, 0, |request| {
            assert_eq!(request.endpoint, 0x02);
            assert_eq!(request.length, 0);
            assert_eq!(request.timeout, 0);
            assert!(request.data.is_null());
            Ok(0)
        })
        .unwrap();
        assert_eq!(transferred, 0);
    }

    #[test]
    fn injected_bulk_ioctl_maps_timeout_stall_and_disconnect() {
        for (errno, expected) in [
            (libc::ETIMEDOUT, ErrorKind::Timeout),
            (libc::EPIPE, ErrorKind::Pipe),
            (libc::ENODEV, ErrorKind::NoDevice),
            (libc::ESHUTDOWN, ErrorKind::NoDevice),
            (libc::EACCES, ErrorKind::AccessDenied),
            (libc::EPERM, ErrorKind::AccessDenied),
            (libc::EBUSY, ErrorKind::Busy),
        ] {
            let mut data = [0_u8; 8];
            let error = usbfs_bulk_transfer_with(0x81, &mut data, 100, |_| {
                Err(io::Error::from_raw_os_error(errno))
            })
            .unwrap_err();
            assert_eq!(error.kind(), expected, "errno {errno}");
        }
    }

    #[test]
    fn injected_bulk_ioctl_rejects_impossible_completion_length() {
        let mut data = [0_u8; 8];
        let error = usbfs_bulk_transfer_with(0x81, &mut data, 100, |_| Ok(9)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn validates_transfer_length_against_usbfs_unsigned_int_width() {
        assert_eq!(validate_transfer_length(0).unwrap(), 0);
        assert_eq!(validate_transfer_length(4096).unwrap(), 4096);
        assert_eq!(
            validate_transfer_length(libc::c_uint::MAX as usize).unwrap(),
            libc::c_uint::MAX
        );
        if usize::BITS > libc::c_uint::BITS {
            let too_large = (libc::c_uint::MAX as usize) + 1;
            assert_eq!(
                validate_transfer_length(too_large).unwrap_err().kind(),
                ErrorKind::InvalidParameter
            );
        }
    }

    #[test]
    fn injected_clear_halt_uses_usbfs_uapi_and_endpoint_address() {
        let mut called = false;
        usbfs_clear_halt_with(0x81, |endpoint| {
            called = true;
            assert_eq!(*endpoint, 0x81);
            Ok(())
        })
        .unwrap();
        assert!(called);
        assert_eq!(USBDEVFS_CLEAR_HALT, super::ior::<libc::c_uint>(21));
    }

    #[test]
    fn clear_halt_rejects_endpoint_zero_and_reserved_address_bits() {
        for address in [0x00, 0x80, 0x91] {
            assert_eq!(
                usbfs_clear_halt_with(address, |_| Ok(()))
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidParameter
            );
        }
    }

    #[test]
    fn clear_halt_maps_native_errors() {
        for (errno, expected) in [
            (libc::ENODEV, ErrorKind::NoDevice),
            (libc::EPIPE, ErrorKind::Pipe),
            (libc::EACCES, ErrorKind::AccessDenied),
            (libc::EBUSY, ErrorKind::Busy),
            (libc::EINVAL, ErrorKind::InvalidParameter),
        ] {
            let error = usbfs_clear_halt_with(0x81, |_| Err(io::Error::from_raw_os_error(errno)))
                .unwrap_err();
            assert_eq!(error.kind(), expected, "errno {errno}");
        }
    }

    #[test]
    fn clear_halt_requires_claimed_active_bulk_or_interrupt_endpoint() {
        let model =
            nrusb_core::parse_configuration_model(&CONFIGURATION_WITH_BULK_ENDPOINT).unwrap();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        let endpoints = super::endpoint_bindings(&model);
        let mut called = false;
        let unclaimed = endpoint_operation_with(&state, &endpoints, 0, 0x81, || {
            called = true;
            Ok(())
        });
        assert_eq!(unclaimed.unwrap_err().kind(), ErrorKind::NotFound);
        assert!(!called);

        state.claim_interface(&model, 0).unwrap();
        endpoint_operation_with(&state, &endpoints, 0, 0x81, || {
            called = true;
            Ok(())
        })
        .unwrap();
        assert!(called);

        let interrupt_endpoint = [endpoint(0, 0, 0x81, EndpointTransferType::Interrupt)];
        endpoint_operation_with(&state, &interrupt_endpoint, 0, 0x81, || Ok(())).unwrap();

        let control_endpoint = [endpoint(0, 0, 0x81, EndpointTransferType::Control)];
        let rejected = endpoint_operation_with(&state, &control_endpoint, 0, 0x81, || Ok(()));
        assert_eq!(rejected.unwrap_err().kind(), ErrorKind::InvalidParameter);
    }

    #[test]
    fn clear_halt_holds_session_and_endpoint_locks_until_ioctl_finishes() {
        let model =
            nrusb_core::parse_configuration_model(&CONFIGURATION_WITH_BULK_ENDPOINT).unwrap();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        let session = std::sync::Mutex::new(state);
        let active_endpoints = std::sync::Mutex::new(Some(super::endpoint_bindings(&model)));
        endpoint_operation_locked(&session, &active_endpoints, 0, 0x81, || {
            assert!(session.try_lock().is_err());
            assert!(active_endpoints.try_lock().is_err());
            Ok(())
        })
        .unwrap();
        assert!(session.try_lock().is_ok());
        assert!(active_endpoints.try_lock().is_ok());
    }

    #[test]
    fn stalled_transfer_can_clear_halt_and_retry_successfully() {
        let mut data = [0_u8; 8];
        let first = usbfs_bulk_transfer_with(0x81, &mut data, 100, |_| {
            Err(io::Error::from_raw_os_error(libc::EPIPE))
        });
        assert_eq!(first.unwrap_err().kind(), ErrorKind::Pipe);

        let mut cleared = false;
        usbfs_clear_halt_with(0x81, |endpoint| {
            assert_eq!(*endpoint, 0x81);
            cleared = true;
            Ok(())
        })
        .unwrap();
        assert!(cleared);

        let retried = usbfs_bulk_transfer_with(0x81, &mut data, 100, |_| Ok(8)).unwrap();
        assert_eq!(retried, 8);
    }

    const CONFIGURATION_WITH_BULK_ENDPOINT: [u8; 25] = [
        9, 2, 25, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 0xff, 0, 0, 0, 7, 5, 0x81, 2, 64, 0, 0,
    ];

    #[test]
    fn endpoint_transfer_holds_state_and_endpoint_locks_until_completion() {
        let model =
            nrusb_core::parse_configuration_model(&CONFIGURATION_WITH_BULK_ENDPOINT).unwrap();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        let session = std::sync::Mutex::new(state);
        let active_endpoints = std::sync::Mutex::new(Some(super::endpoint_bindings(&model)));

        let transferred = endpoint_transfer_locked(
            &session,
            &active_endpoints,
            0,
            0x81,
            EndpointTransferType::Bulk,
            || {
                assert!(session.try_lock().is_err());
                assert!(active_endpoints.try_lock().is_err());
                Ok(5)
            },
        )
        .unwrap();

        assert_eq!(transferred, 5);
        assert!(session.try_lock().is_ok());
        assert!(active_endpoints.try_lock().is_ok());
    }

    #[test]
    fn endpoint_transfer_injects_success_only_after_claim_and_validation() {
        let model =
            nrusb_core::parse_configuration_model(&CONFIGURATION_WITH_BULK_ENDPOINT).unwrap();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        let endpoints = super::endpoint_bindings(&model);
        let mut called = false;
        let unclaimed = endpoint_transfer_with(
            &state,
            &endpoints,
            0,
            0x81,
            EndpointTransferType::Bulk,
            || {
                called = true;
                Ok(3)
            },
        );
        assert_eq!(unclaimed.unwrap_err().kind(), ErrorKind::NotFound);
        assert!(!called);

        state.claim_interface(&model, 0).unwrap();
        let transferred = endpoint_transfer_with(
            &state,
            &endpoints,
            0,
            0x81,
            EndpointTransferType::Bulk,
            || {
                called = true;
                Ok(3)
            },
        )
        .unwrap();
        assert_eq!(transferred, 3);
        assert!(called);
    }

    #[test]
    fn endpoint_transfer_does_not_invoke_native_operation_for_invalid_endpoint() {
        let model =
            nrusb_core::parse_configuration_model(&CONFIGURATION_WITH_BULK_ENDPOINT).unwrap();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        let endpoints = super::endpoint_bindings(&model);
        let mut called = false;
        let result = endpoint_transfer_with(
            &state,
            &endpoints,
            0,
            0x81,
            EndpointTransferType::Interrupt,
            || {
                called = true;
                Ok(0)
            },
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidParameter);
        assert!(!called);
    }

    #[test]
    fn endpoint_transfer_propagates_native_failure_without_changing_session() {
        let model =
            nrusb_core::parse_configuration_model(&CONFIGURATION_WITH_BULK_ENDPOINT).unwrap();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        let endpoints = super::endpoint_bindings(&model);
        let result = endpoint_transfer_with(
            &state,
            &endpoints,
            0,
            0x81,
            EndpointTransferType::Bulk,
            || Err(nrusb_core::UsbError::new(ErrorKind::Timeout)),
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Timeout);
        assert_eq!(state.active_alternate_setting(0), Some(0));
        assert_eq!(state.claimed_interface_count(), 1);
    }

    #[test]
    fn endpoint_transfer_propagates_disconnect_without_native_operation() {
        let mut state = SessionState::new();
        state.disconnect().unwrap();
        let mut called = false;
        let result =
            endpoint_transfer_with(&state, &[], 0, 0x81, EndpointTransferType::Bulk, || {
                called = true;
                Ok(0)
            });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::NoDevice);
        assert!(!called);
    }

    #[test]
    fn control_request_preserves_usb_setup_fields() {
        let request = ControlRequest::new(USB_DIRECTION_IN, 6, 0x0100, 0, 18);
        assert_eq!(request.request_type, 0x80);
        assert_eq!(request.request, 6);
        assert_eq!(request.value, u16::from(USB_DESCRIPTOR_DEVICE) << 8);
        assert_eq!(request.length, 18);
    }

    const CONFIGURATION_STREAM: [u8; 18] =
        [9, 2, 18, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 0, 0xff, 0, 0, 0];

    #[test]
    fn reads_configuration_header_then_complete_stream() {
        let mut calls = 0;
        let bytes = read_configuration_descriptor_with(0, 1, |request, output| {
            calls += 1;
            assert_eq!(request.request_type, USB_DIRECTION_IN);
            assert_eq!(request.request, 6);
            assert_eq!(request.value, u16::from(USB_DESCRIPTOR_CONFIGURATION) << 8);
            assert_eq!(request.index, 0);
            assert_eq!(request.length as usize, output.len());
            if calls == 1 {
                output.copy_from_slice(&CONFIGURATION_STREAM[..9]);
                Ok(9)
            } else {
                output.copy_from_slice(&CONFIGURATION_STREAM);
                Ok(CONFIGURATION_STREAM.len())
            }
        })
        .unwrap();

        assert_eq!(calls, 2);
        assert_eq!(bytes, CONFIGURATION_STREAM);
    }

    #[test]
    fn rejects_configuration_index_outside_device_descriptor_count() {
        let mut called = false;
        let result = read_configuration_descriptor_with(1, 1, |_, _| {
            called = true;
            Ok(0)
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidParameter);
        assert!(!called);
    }

    #[test]
    fn rejects_short_configuration_header() {
        let result = read_configuration_descriptor_with(0, 1, |_, output| {
            output[..8].copy_from_slice(&CONFIGURATION_STREAM[..8]);
            Ok(8)
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_configuration_total_length_smaller_than_header() {
        let result = read_configuration_descriptor_with(0, 1, |_, output| {
            output.copy_from_slice(&[9, 2, 8, 0, 0, 1, 0, 0x80, 50]);
            Ok(9)
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_invalid_configuration_header_type() {
        let result = read_configuration_descriptor_with(0, 1, |_, output| {
            output.copy_from_slice(&[9, 1, 18, 0, 1, 1, 0, 0x80, 50]);
            Ok(9)
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_short_configuration_body() {
        let mut calls = 0;
        let result = read_configuration_descriptor_with(0, 1, |_, output| {
            calls += 1;
            if calls == 1 {
                output.copy_from_slice(&CONFIGURATION_STREAM[..9]);
                Ok(9)
            } else {
                output[..17].copy_from_slice(&CONFIGURATION_STREAM[..17]);
                Ok(17)
            }
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_malformed_configuration_hierarchy() {
        let malformed = [9, 2, 18, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 0xff, 0, 0, 0];
        let result = read_configuration_descriptor_with(0, 1, |_, output| {
            if output.len() == 9 {
                output.copy_from_slice(&malformed[..9]);
                Ok(9)
            } else {
                output.copy_from_slice(&malformed);
                Ok(malformed.len())
            }
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn verifies_live_device_descriptor_against_snapshot() {
        let descriptor = nrusb_core::DeviceDescriptor {
            vendor_id: 0x1234,
            product_id: 0x5678,
            device_version: 0x0100,
            class_code: 0,
            subclass_code: 0,
            protocol_code: 0,
            num_configurations: 1,
        };
        assert!(verify_device_descriptor_match(descriptor, descriptor).is_ok());

        let changed = nrusb_core::DeviceDescriptor {
            product_id: 0x9999,
            ..descriptor
        };
        assert_eq!(
            verify_device_descriptor_match(descriptor, changed)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn maps_usbfs_errno_categories() {
        for (errno, expected) in [
            (libc::ENODEV, ErrorKind::NoDevice),
            (libc::EACCES, ErrorKind::AccessDenied),
            (libc::EBUSY, ErrorKind::Busy),
            (libc::ETIMEDOUT, ErrorKind::Timeout),
            (libc::EPIPE, ErrorKind::Pipe),
            (libc::EINVAL, ErrorKind::InvalidParameter),
            (libc::ENOTTY, ErrorKind::NotSupported),
            (libc::EOPNOTSUPP, ErrorKind::NotSupported),
        ] {
            assert_eq!(
                map_errno(io::Error::from_raw_os_error(errno)).kind(),
                expected
            );
        }
    }

    const CONFIGURATION: [u8; 18] = [9, 2, 18, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 0, 0xff, 0, 0, 0];

    fn test_handle(state: SessionState) -> LinuxDeviceHandle {
        LinuxDeviceHandle {
            info: nrusb_core::DeviceInfo {
                id: nrusb_core::DeviceId::new(nrusb_core::BackendId::new("linux-usbfs"), 1),
                descriptor: nrusb_core::DeviceDescriptor {
                    vendor_id: 1,
                    product_id: 2,
                    device_version: 0x0100,
                    class_code: 0,
                    subclass_code: 0,
                    protocol_code: 0,
                    num_configurations: 1,
                },
                speed: nrusb_core::DeviceSpeed::Full,
            },
            _file: std::fs::File::open("/dev/null").unwrap(),
            urb_queue: std::sync::Mutex::new(crate::UrbQueue::new()),
            session: std::sync::Mutex::new(state),
            active_endpoints: std::sync::Mutex::new(None),
        }
    }

    #[test]
    fn recognizes_standard_configuration_and_interface_transition_requests() {
        assert!(super::is_configuration_transition_request(
            ControlRequest::new(0x00, 9, 1, 0, 0,)
        ));
        assert!(super::is_configuration_transition_request(
            ControlRequest::new(0x01, 11, 0, 0, 0,)
        ));
        assert!(!super::is_configuration_transition_request(
            ControlRequest::new(0x21, 9, 1, 0, 0,)
        ));
        assert!(!super::is_configuration_transition_request(
            ControlRequest::new(0x80, 9, 1, 0, 0,)
        ));
    }

    #[test]
    fn prepared_async_transfer_blocks_state_changes_until_discarded() {
        let handle = test_handle(SessionState::new());
        let id = handle
            .prepare_async_transfer(0x81, EndpointTransferType::Bulk, vec![1, 2, 3])
            .unwrap();

        let queue = handle.urb_queue.lock().unwrap();
        assert_eq!(queue.pending_count(), 1);
        drop(queue);

        handle.discard_prepared_async_transfer(id).unwrap();
        assert_eq!(handle.urb_queue.lock().unwrap().pending_count(), 0);
    }

    #[test]
    fn rejects_control_buffer_length_mismatch_before_ioctl() {
        let handle = test_handle(SessionState::new());
        let request = ControlRequest::new(USB_DIRECTION_IN, 6, 0x0100, 0, 2);
        let mut buffer = [0_u8; 1];
        assert_eq!(
            handle
                .control_transfer(request, &mut buffer, 100)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidParameter
        );
    }

    #[test]
    fn failed_configuration_ioctl_does_not_commit_session_state() {
        let handle = test_handle(SessionState::new());
        let model = nrusb_core::parse_configuration_model(&CONFIGURATION).unwrap();
        assert_eq!(
            handle.set_configuration(&model).unwrap_err().kind(),
            ErrorKind::NotSupported
        );
        assert_eq!(handle.active_configuration().unwrap(), None);
    }

    #[test]
    fn failed_claim_ioctl_does_not_commit_interface_ownership() {
        let model = nrusb_core::parse_configuration_model(&CONFIGURATION).unwrap();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        let handle = test_handle(state);
        assert_eq!(
            handle.claim_interface(&model, 0).unwrap_err().kind(),
            ErrorKind::NotSupported
        );
        assert_eq!(handle.claimed_interface_count().unwrap(), 0);
    }

    #[test]
    fn failed_release_ioctl_keeps_interface_ownership() {
        let model = nrusb_core::parse_configuration_model(&CONFIGURATION).unwrap();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        let handle = test_handle(state);
        assert_eq!(
            handle.release_interface(0).unwrap_err().kind(),
            ErrorKind::NotSupported
        );
        assert_eq!(handle.claimed_interface_count().unwrap(), 1);
    }
}
