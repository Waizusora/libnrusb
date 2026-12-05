//! Owned USBFS asynchronous-transfer state and URB ABI foundation.
//!
//! This module owns USBFS asynchronous URBs and implements the native ioctl
//! boundary. Device-handle integration and hardware validation are tracked separately.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;
use std::pin::Pin;

use nrusb_core::{EndpointTransferType, ErrorKind, UsbError};

/// Opaque identity for one asynchronous transfer owned by a USBFS queue.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct UrbId(u64);

impl UrbId {
    /// Returns the monotonically allocated transfer identity.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Lifecycle state of a transfer whose native completion has not yet been reaped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UrbState {
    /// The transfer is owned by the queue but has not been submitted.
    Prepared,
    /// The kernel accepted the transfer and may access its URB and buffer.
    Submitted,
    /// Cancellation was accepted, but the kernel completion has not been reaped.
    CancellationRequested,
}

/// Completion record returned after the native URB has been reaped.
#[derive(Debug, Eq, PartialEq)]
pub struct UrbCompletion {
    /// Identity assigned when the transfer was prepared.
    pub id: UrbId,
    /// Number of bytes reported by the kernel as transferred.
    pub actual_length: usize,
    /// Transfer result translated from the kernel URB status.
    pub result: Result<usize, UsbError>,
    /// True when cancellation had been requested before the URB was reaped.
    pub cancellation_requested: bool,
    /// Owned transfer buffer, including any data received by an IN transfer.
    pub data: Vec<u8>,
}

/// Safe description of a prepared native URB request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UrbRequestInfo {
    /// Endpoint address including its direction bit.
    pub endpoint: u8,
    /// Bulk or interrupt transfer type encoded in the native URB.
    pub transfer_type: EndpointTransferType,
    /// Requested buffer length in bytes.
    pub buffer_length: usize,
}

/// Owns all userspace memory associated with one USBFS asynchronous URB.
///
/// The URB descriptor and data buffer are separately heap allocated. Moving
/// this owner or storing it in a hash map therefore does not move either
/// allocation while the kernel may retain their addresses.
#[derive(Debug)]
struct OwnedUrb {
    state: UrbState,
    buffer: Box<[u8]>,
    urb: Pin<Box<UsbDevFsUrb>>,
}

impl OwnedUrb {
    fn new(
        endpoint: u8,
        transfer_type: EndpointTransferType,
        buffer: Vec<u8>,
    ) -> Result<Self, UsbError> {
        validate_endpoint(endpoint, transfer_type)?;
        let buffer_length =
            i32::try_from(buffer.len()).map_err(|_| UsbError::new(ErrorKind::InvalidParameter))?;
        let mut buffer = buffer.into_boxed_slice();
        let buffer_address = if buffer.is_empty() {
            0
        } else {
            buffer.as_mut_ptr() as usize
        };
        let urb_type = match transfer_type {
            EndpointTransferType::Bulk => USBDEVFS_URB_TYPE_BULK,
            EndpointTransferType::Interrupt => USBDEVFS_URB_TYPE_INTERRUPT,
            EndpointTransferType::Control | EndpointTransferType::Isochronous => {
                return Err(UsbError::new(ErrorKind::NotSupported));
            }
        };
        let urb = Box::pin(UsbDevFsUrb {
            transfer_type: urb_type,
            endpoint,
            status: 0,
            flags: 0,
            buffer: buffer_address,
            buffer_length,
            actual_length: 0,
            start_frame: 0,
            number_of_packets: 0,
            error_count: 0,
            signr: 0,
            usercontext: 0,
        });

        Ok(Self {
            state: UrbState::Prepared,
            buffer,
            urb,
        })
    }
}

/// Tracks prepared and submitted asynchronous USBFS transfers.
///
/// A transfer remains owned by this queue after cancellation is requested.
/// Its URB and buffer are released only by `complete`, which represents a
/// completion already returned by the native REAPURB operation.
#[derive(Debug)]
pub struct UrbQueue {
    next_id: u64,
    transfers: HashMap<UrbId, OwnedUrb>,
    pointer_index: HashMap<usize, UrbId>,
}

impl UrbQueue {
    /// Creates an empty transfer queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: 1,
            transfers: HashMap::new(),
            pointer_index: HashMap::new(),
        }
    }

    /// Prepares an owned bulk or interrupt transfer without submitting it.
    ///
    /// Endpoint zero, reserved endpoint-address bits, unsupported transfer
    /// types, and buffers too large for the USBFS signed length field are
    /// rejected before an ID is allocated.
    pub fn prepare(
        &mut self,
        endpoint: u8,
        transfer_type: EndpointTransferType,
        buffer: Vec<u8>,
    ) -> Result<UrbId, UsbError> {
        validate_endpoint(endpoint, transfer_type)?;
        if i32::try_from(buffer.len()).is_err() {
            return Err(UsbError::new(ErrorKind::InvalidParameter));
        }
        let id = UrbId(self.next_id);
        let next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| UsbError::new(ErrorKind::Backend))?;
        let transfer = OwnedUrb::new(endpoint, transfer_type, buffer)?;
        let urb_address = transfer.urb.as_ref().get_ref() as *const UsbDevFsUrb as usize;
        self.transfers.insert(id, transfer);
        self.pointer_index.insert(urb_address, id);
        self.next_id = next_id;
        Ok(id)
    }

    /// Discards a prepared transfer without issuing a native ioctl.
    /// Submitted or cancellation-pending transfers cannot be discarded.
    pub fn discard_prepared(&mut self, id: UrbId) -> Result<(), UsbError> {
        let transfer = self
            .transfers
            .get(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
        if transfer.state != UrbState::Prepared {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        self.remove_transfer(id);
        Ok(())
    }

    /// Submits a prepared URB through an injectable native-call boundary.
    /// The queue commits Submitted only after the syscall callback succeeds.
    /// On failure, the never-submitted entry is removed and its memory released.
    pub fn submit_with<F>(&mut self, id: UrbId, submit: F) -> Result<(), UsbError>
    where
        F: FnOnce(usize) -> io::Result<()>,
    {
        let transfer = self
            .transfers
            .get(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
        if transfer.state != UrbState::Prepared {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let pointer = transfer.urb.as_ref().get_ref() as *const UsbDevFsUrb as usize;
        if let Err(error) = submit(pointer) {
            self.remove_transfer(id);
            return Err(map_io_error(error));
        }
        self.mark_submitted(id)
    }

    /// Cancels a submitted URB through an injectable native-call boundary.
    /// A successful discard is nonterminal; ownership remains until reap.
    pub fn cancel_with<F>(&mut self, id: UrbId, cancel: F) -> Result<(), UsbError>
    where
        F: FnOnce(usize) -> io::Result<()>,
    {
        let transfer = self
            .transfers
            .get(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
        if transfer.state != UrbState::Submitted {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let pointer = transfer.urb.as_ref().get_ref() as *const UsbDevFsUrb as usize;
        cancel(pointer).map_err(map_io_error)?;
        self.request_cancel(id)
    }

    /// Reaps one completion through an injectable nonblocking native-call boundary.
    /// The returned pointer is checked against the owned pointer index before
    /// any descriptor field is read.
    pub fn reap_with<F>(&mut self, reap: F) -> Result<Option<UrbCompletion>, UsbError>
    where
        F: FnOnce() -> io::Result<Option<usize>>,
    {
        let Some(pointer) = reap().map_err(map_io_error)? else {
            return Ok(None);
        };
        let id = self
            .pointer_index
            .get(&pointer)
            .copied()
            .ok_or_else(|| UsbError::new(ErrorKind::InvalidData))?;
        let transfer = self
            .transfers
            .get(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::Backend))?;
        let expected = transfer.urb.as_ref().get_ref() as *const UsbDevFsUrb as usize;
        if expected != pointer
            || !matches!(
                transfer.state,
                UrbState::Submitted | UrbState::CancellationRequested
            )
        {
            return Err(UsbError::new(ErrorKind::InvalidData));
        }
        // SAFETY: the pointer was matched to a pinned URB owned by this queue;
        // REAPURBNDELAY returned it, so the kernel has relinquished ownership.
        let native = unsafe { &*(pointer as *const UsbDevFsUrb) };
        self.complete(id, native.status, native.actual_length)
            .map(Some)
    }

    /// Calls USBDEVFS_SUBMITURB for a prepared transfer.
    #[allow(dead_code)] // Wired into LinuxDeviceHandle in the next integration stage.
    pub(crate) fn submit(&mut self, fd: RawFd, id: UrbId) -> Result<(), UsbError> {
        self.submit_with(id, |pointer| ioctl_submit(fd, pointer))
    }

    /// Calls USBDEVFS_DISCARDURB for a submitted transfer.
    #[allow(dead_code)] // Wired into LinuxDeviceHandle in the next integration stage.
    pub(crate) fn cancel(&mut self, fd: RawFd, id: UrbId) -> Result<(), UsbError> {
        self.cancel_with(id, |pointer| ioctl_discard(fd, pointer))
    }

    /// Calls USBDEVFS_REAPURBNDELAY and returns one completion, if available.
    #[allow(dead_code)] // Wired into LinuxDeviceHandle in the next integration stage.
    pub(crate) fn reap_nonblocking(
        &mut self,
        fd: RawFd,
    ) -> Result<Option<UrbCompletion>, UsbError> {
        self.reap_with(|| ioctl_reap_nonblocking(fd))
    }

    fn remove_transfer(&mut self, id: UrbId) {
        if let Some(transfer) = self.transfers.remove(&id) {
            let pointer = transfer.urb.as_ref().get_ref() as *const UsbDevFsUrb as usize;
            self.pointer_index.remove(&pointer);
        }
    }

    /// Marks a prepared transfer as accepted by USBDEVFS_SUBMITURB.
    pub fn mark_submitted(&mut self, id: UrbId) -> Result<(), UsbError> {
        let transfer = self
            .transfers
            .get_mut(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
        if transfer.state != UrbState::Prepared {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        transfer.state = UrbState::Submitted;
        Ok(())
    }

    /// Records successful USBDEVFS_DISCARDURB submission.
    ///
    /// This is not a terminal completion. The transfer and its buffer remain
    /// owned until the kernel returns its URB through REAPURB.
    pub fn request_cancel(&mut self, id: UrbId) -> Result<(), UsbError> {
        let transfer = self
            .transfers
            .get_mut(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
        if transfer.state != UrbState::Submitted {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        transfer.state = UrbState::CancellationRequested;
        Ok(())
    }

    /// Completes and removes a transfer after its URB has been reaped.
    ///
    /// The kernel's `status` field is zero on success and a negative errno
    /// value on failure. The transfer is removed exactly once; a second
    /// completion attempt returns NotFound.
    pub fn complete(
        &mut self,
        id: UrbId,
        status: i32,
        actual_length: i32,
    ) -> Result<UrbCompletion, UsbError> {
        let transfer = self
            .transfers
            .get(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
        if !matches!(
            transfer.state,
            UrbState::Submitted | UrbState::CancellationRequested
        ) {
            return Err(UsbError::new(ErrorKind::Busy));
        }

        let actual_length = match usize::try_from(actual_length) {
            Ok(length) if length <= transfer.buffer.len() => length,
            _ => {
                // REAPURB has already returned ownership to userspace. Even a
                // malformed completion must retire the entry and release it.
                self.remove_transfer(id);
                return Err(UsbError::new(ErrorKind::InvalidData));
            }
        };

        let transfer = self
            .transfers
            .remove(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::Backend))?;
        let pointer = transfer.urb.as_ref().get_ref() as *const UsbDevFsUrb as usize;
        self.pointer_index.remove(&pointer);
        let cancellation_requested = transfer.state == UrbState::CancellationRequested;
        let result = if status == 0 {
            Ok(actual_length)
        } else {
            Err(map_urb_status(status))
        };

        Ok(UrbCompletion {
            id,
            actual_length,
            result,
            cancellation_requested,
            data: transfer.buffer.into_vec(),
        })
    }

    /// Returns the safe request fields for a queued transfer.
    pub fn request_info(&self, id: UrbId) -> Result<UrbRequestInfo, UsbError> {
        let transfer = self
            .transfers
            .get(&id)
            .ok_or_else(|| UsbError::new(ErrorKind::NotFound))?;
        let native = transfer.urb.as_ref().get_ref();
        let transfer_type = match native.transfer_type {
            USBDEVFS_URB_TYPE_BULK => EndpointTransferType::Bulk,
            USBDEVFS_URB_TYPE_INTERRUPT => EndpointTransferType::Interrupt,
            _ => return Err(UsbError::new(ErrorKind::Backend)),
        };
        Ok(UrbRequestInfo {
            endpoint: native.endpoint,
            transfer_type,
            buffer_length: usize::try_from(native.buffer_length)
                .map_err(|_| UsbError::new(ErrorKind::InvalidData))?,
        })
    }

    /// Returns the current state of a queued transfer.
    #[must_use]
    pub fn state(&self, id: UrbId) -> Option<UrbState> {
        self.transfers.get(&id).map(|transfer| transfer.state)
    }

    /// Returns the number of transfers whose completions have not been reaped.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.transfers.len()
    }
}

impl Default for UrbQueue {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_endpoint(endpoint: u8, transfer_type: EndpointTransferType) -> Result<(), UsbError> {
    if endpoint & 0x70 != 0 || endpoint & 0x0f == 0 {
        return Err(UsbError::new(ErrorKind::InvalidParameter));
    }
    if !matches!(
        transfer_type,
        EndpointTransferType::Bulk | EndpointTransferType::Interrupt
    ) {
        return Err(UsbError::new(ErrorKind::NotSupported));
    }
    Ok(())
}

fn map_io_error(error: io::Error) -> UsbError {
    let kind = match error.raw_os_error() {
        Some(libc::EAGAIN) => ErrorKind::Busy,
        Some(libc::ENODEV) | Some(libc::ESHUTDOWN) => ErrorKind::NoDevice,
        Some(libc::EACCES) | Some(libc::EPERM) => ErrorKind::AccessDenied,
        Some(libc::EINVAL) => ErrorKind::InvalidParameter,
        Some(libc::ENOENT) => ErrorKind::NotFound,
        Some(libc::EBUSY) => ErrorKind::Busy,
        _ => ErrorKind::Io,
    };
    UsbError::new(kind)
}

const fn ioctl_code(direction: u32, number: u32, size: usize) -> libc::c_ulong {
    ((direction << 30) | ((b'U' as u32) << 8) | number | ((size as u32) << 16)) as libc::c_ulong
}

const USBDEVFS_SUBMITURB: libc::c_ulong = ioctl_code(2, 10, size_of::<UsbDevFsUrb>());
const USBDEVFS_DISCARDURB: libc::c_ulong = ioctl_code(0, 11, 0);
const USBDEVFS_REAPURBNDELAY: libc::c_ulong = ioctl_code(1, 13, size_of::<usize>());

fn ioctl_submit(fd: RawFd, pointer: usize) -> io::Result<()> {
    // SAFETY: pointer references a pinned queue-owned UAPI descriptor.
    let result = unsafe { libc::ioctl(fd, USBDEVFS_SUBMITURB, pointer as *mut libc::c_void) };
    ioctl_status(result)
}

fn ioctl_discard(fd: RawFd, pointer: usize) -> io::Result<()> {
    // SAFETY: pointer references a submitted, pinned queue-owned UAPI descriptor.
    let result = unsafe { libc::ioctl(fd, USBDEVFS_DISCARDURB, pointer as *mut libc::c_void) };
    ioctl_status(result)
}

fn ioctl_reap_nonblocking(fd: RawFd) -> io::Result<Option<usize>> {
    let mut completed: *mut libc::c_void = std::ptr::null_mut();
    // SAFETY: the kernel writes one returned URB pointer into this valid output slot.
    let result = unsafe { libc::ioctl(fd, USBDEVFS_REAPURBNDELAY, &mut completed) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EAGAIN) {
            return Ok(None);
        }
        return Err(error);
    }
    if completed.is_null() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(Some(completed as usize))
}

fn ioctl_status(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn map_urb_status(status: i32) -> UsbError {
    let errno = status.saturating_neg();
    let kind = match errno {
        libc::ECANCELED | libc::ECONNRESET | libc::ENOENT => ErrorKind::Cancelled,
        libc::ENODEV | libc::ESHUTDOWN => ErrorKind::NoDevice,
        libc::ETIMEDOUT => ErrorKind::Timeout,
        libc::EPIPE => ErrorKind::Pipe,
        libc::EACCES | libc::EPERM => ErrorKind::AccessDenied,
        libc::EBUSY => ErrorKind::Busy,
        libc::EINVAL => ErrorKind::InvalidParameter,
        libc::EOPNOTSUPP => ErrorKind::NotSupported,
        _ => ErrorKind::Io,
    };
    UsbError::new(kind)
}

// Linux UAPI: include/uapi/linux/usbdevice_fs.h. Pointer-valued fields use
// usize, which has the same size and alignment as a native pointer on the
// target ABI while keeping this descriptor Send-compatible for queue ownership.
#[repr(C)]
#[derive(Debug)]
#[allow(dead_code)] // Remaining fields are populated/consumed by native ioctl integration in the next stage.
struct UsbDevFsUrb {
    transfer_type: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: usize,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    number_of_packets: i32,
    error_count: i32,
    signr: u32,
    usercontext: usize,
}

const USBDEVFS_URB_TYPE_BULK: u8 = 3;
const USBDEVFS_URB_TYPE_INTERRUPT: u8 = 1;

/// Returns the native base USBFS URB structure size for the current target.
#[must_use]
pub const fn usbfs_urb_abi_size() -> usize {
    size_of::<UsbDevFsUrb>()
}

#[cfg(test)]
mod tests {
    use super::{
        map_urb_status, usbfs_urb_abi_size, UrbQueue, UrbState, USBDEVFS_URB_TYPE_BULK,
        USBDEVFS_URB_TYPE_INTERRUPT,
    };
    use nrusb_core::{EndpointTransferType, ErrorKind};

    #[test]
    fn allocates_unique_ids_and_prepares_bulk_and_interrupt_urbs() {
        let mut queue = UrbQueue::new();
        let bulk = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![0; 32])
            .unwrap();
        let interrupt = queue
            .prepare(0x82, EndpointTransferType::Interrupt, vec![0; 8])
            .unwrap();

        assert_ne!(bulk, interrupt);
        assert_eq!(bulk.get(), 1);
        assert_eq!(interrupt.get(), 2);
        assert_eq!(queue.state(bulk), Some(UrbState::Prepared));
        assert_eq!(queue.state(interrupt), Some(UrbState::Prepared));
        assert_eq!(queue.pending_count(), 2);

        assert_eq!(
            queue.request_info(bulk).unwrap(),
            super::UrbRequestInfo {
                endpoint: 0x81,
                transfer_type: EndpointTransferType::Bulk,
                buffer_length: 32,
            }
        );
        assert_eq!(
            queue.request_info(interrupt).unwrap(),
            super::UrbRequestInfo {
                endpoint: 0x82,
                transfer_type: EndpointTransferType::Interrupt,
                buffer_length: 8,
            }
        );
        assert_eq!(
            queue.transfers.get(&bulk).unwrap().urb.transfer_type,
            USBDEVFS_URB_TYPE_BULK
        );
        assert_eq!(
            queue.transfers.get(&interrupt).unwrap().urb.transfer_type,
            USBDEVFS_URB_TYPE_INTERRUPT
        );
    }

    #[test]
    fn urb_and_buffer_addresses_remain_stable_when_queue_grows() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![0; 64])
            .unwrap();
        let urb_address = queue.transfers.get(&id).unwrap().urb.as_ref().get_ref() as *const _;
        let buffer_address = queue.transfers.get(&id).unwrap().buffer.as_ptr();

        for _ in 0..128 {
            queue
                .prepare(0x82, EndpointTransferType::Interrupt, vec![0; 16])
                .unwrap();
        }

        let transfer = queue.transfers.get(&id).unwrap();
        assert_eq!(urb_address, transfer.urb.as_ref().get_ref() as *const _);
        assert_eq!(buffer_address, transfer.buffer.as_ptr());
        assert_eq!(transfer.urb.buffer, buffer_address as usize);
    }

    #[test]
    fn rejects_invalid_endpoint_and_unsupported_transfer_type() {
        let mut queue = UrbQueue::new();
        for endpoint in [0x00, 0x80, 0x91] {
            assert_eq!(
                queue
                    .prepare(endpoint, EndpointTransferType::Bulk, vec![1])
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidParameter
            );
        }
        assert_eq!(
            queue
                .prepare(0x81, EndpointTransferType::Isochronous, vec![1])
                .unwrap_err()
                .kind(),
            ErrorKind::NotSupported
        );
        assert_eq!(queue.pending_count(), 0);
    }

    #[test]
    fn submission_and_cancellation_are_nonterminal_state_transitions() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x01, EndpointTransferType::Bulk, vec![1, 2, 3])
            .unwrap();

        assert_eq!(queue.mark_submitted(id), Ok(()));
        assert_eq!(queue.state(id), Some(UrbState::Submitted));
        assert_eq!(queue.pending_count(), 1);
        assert_eq!(queue.request_cancel(id), Ok(()));
        assert_eq!(queue.state(id), Some(UrbState::CancellationRequested));
        assert_eq!(queue.pending_count(), 1);
        assert_eq!(
            queue.request_cancel(id).unwrap_err().kind(),
            ErrorKind::Busy
        );
    }

    #[test]
    fn cancellation_does_not_release_buffer_before_reaped_completion() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![7, 8, 9])
            .unwrap();
        queue.mark_submitted(id).unwrap();
        queue.request_cancel(id).unwrap();

        let completion = queue.complete(id, -libc::ECONNRESET, 0).unwrap();
        assert!(completion.cancellation_requested);
        assert_eq!(completion.result.unwrap_err().kind(), ErrorKind::Cancelled);
        assert_eq!(completion.data, vec![7, 8, 9]);
        assert_eq!(queue.pending_count(), 0);
    }

    #[test]
    fn successful_completion_returns_actual_length_and_buffer_once() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![0; 8])
            .unwrap();
        queue.mark_submitted(id).unwrap();

        let completion = queue.complete(id, 0, 5).unwrap();
        assert_eq!(completion.id, id);
        assert_eq!(completion.actual_length, 5);
        assert_eq!(completion.result, Ok(5));
        assert!(!completion.cancellation_requested);
        assert_eq!(completion.data, vec![0; 8]);
        assert_eq!(queue.pending_count(), 0);
        assert_eq!(
            queue.complete(id, 0, 5).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn rejects_impossible_completion_length_and_retires_reaped_urb() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![0; 4])
            .unwrap();
        queue.mark_submitted(id).unwrap();

        assert_eq!(
            queue.complete(id, 0, 5).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(queue.state(id), None);
        assert_eq!(queue.pending_count(), 0);
    }

    #[test]
    fn maps_native_urb_status_to_portable_errors() {
        for (status, expected) in [
            (-libc::ECONNRESET, ErrorKind::Cancelled),
            (-libc::ENOENT, ErrorKind::Cancelled),
            (-libc::ESHUTDOWN, ErrorKind::NoDevice),
            (-libc::ENODEV, ErrorKind::NoDevice),
            (-libc::ETIMEDOUT, ErrorKind::Timeout),
            (-libc::EPIPE, ErrorKind::Pipe),
            (-libc::EACCES, ErrorKind::AccessDenied),
            (-libc::EBUSY, ErrorKind::Busy),
            (-libc::EINVAL, ErrorKind::InvalidParameter),
            (-libc::EOPNOTSUPP, ErrorKind::NotSupported),
        ] {
            assert_eq!(map_urb_status(status).kind(), expected);
        }
    }

    #[test]
    fn reports_native_urb_layout_size() {
        let expected = if usize::BITS == 64 { 56 } else { 44 };
        assert_eq!(usbfs_urb_abi_size(), expected);
    }

    #[test]
    fn submit_failure_retires_prepared_urb_and_success_commits_state() {
        let mut queue = UrbQueue::new();
        let failed = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![1; 4])
            .unwrap();
        let error = queue
            .submit_with(failed, |_| {
                Err(std::io::Error::from_raw_os_error(libc::EACCES))
            })
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AccessDenied);
        assert_eq!(queue.state(failed), None);
        assert_eq!(queue.pending_count(), 0);

        let id = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![1; 4])
            .unwrap();
        let mut seen = 0;
        queue
            .submit_with(id, |pointer| {
                seen = pointer;
                Ok(())
            })
            .unwrap();
        assert_ne!(seen, 0);
        assert_eq!(queue.state(id), Some(UrbState::Submitted));
    }

    #[test]
    fn prepared_transfer_can_be_discarded_but_submitted_transfer_cannot() {
        let mut queue = UrbQueue::new();
        let prepared = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![1, 2])
            .unwrap();
        queue.discard_prepared(prepared).unwrap();
        assert_eq!(queue.state(prepared), None);
        assert_eq!(queue.pending_count(), 0);

        let submitted = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![3, 4])
            .unwrap();
        queue.mark_submitted(submitted).unwrap();
        assert_eq!(
            queue.discard_prepared(submitted).unwrap_err().kind(),
            ErrorKind::Busy
        );
        assert_eq!(queue.pending_count(), 1);
    }

    #[test]
    fn cancellation_failure_preserves_submitted_state() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x01, EndpointTransferType::Bulk, vec![1])
            .unwrap();
        queue.mark_submitted(id).unwrap();
        assert_eq!(
            queue
                .cancel_with(id, |_| Err(std::io::Error::from_raw_os_error(libc::EBUSY)))
                .unwrap_err()
                .kind(),
            ErrorKind::Busy
        );
        assert_eq!(queue.state(id), Some(UrbState::Submitted));
        assert_eq!(queue.pending_count(), 1);
    }

    #[test]
    fn nonblocking_reap_handles_empty_queue_and_rejects_unknown_pointer() {
        let mut queue = UrbQueue::new();
        assert_eq!(queue.reap_with(|| Ok(None)).unwrap(), None);
        assert_eq!(
            queue.reap_with(|| Ok(Some(usize::MAX))).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn completions_can_be_reaped_out_of_submission_order_without_crossing_buffers() {
        let mut queue = UrbQueue::new();
        let first = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![1, 1, 1, 1])
            .unwrap();
        let second = queue
            .prepare(0x82, EndpointTransferType::Interrupt, vec![2, 2, 2, 2, 2])
            .unwrap();
        let third = queue
            .prepare(0x83, EndpointTransferType::Bulk, vec![3, 3, 3])
            .unwrap();

        let mut pointers = Vec::new();
        for id in [first, second, third] {
            queue.mark_submitted(id).unwrap();
            pointers.push(queue.transfers.get(&id).unwrap().urb.as_ref().get_ref()
                as *const super::UsbDevFsUrb as usize);
        }

        for (id, status, actual_length) in
            [(third, 0, 2), (first, -libc::ETIMEDOUT, 1), (second, 0, 5)]
        {
            let transfer = queue.transfers.get_mut(&id).unwrap();
            let native = transfer.urb.as_mut().get_mut();
            native.status = status;
            native.actual_length = actual_length;
        }

        let third_completion = queue.reap_with(|| Ok(Some(pointers[2]))).unwrap().unwrap();
        assert_eq!(third_completion.id, third);
        assert_eq!(third_completion.data, vec![3, 3, 3]);
        assert_eq!(third_completion.result, Ok(2));

        let first_completion = queue.reap_with(|| Ok(Some(pointers[0]))).unwrap().unwrap();
        assert_eq!(first_completion.id, first);
        assert_eq!(first_completion.data, vec![1, 1, 1, 1]);
        assert_eq!(
            first_completion.result.unwrap_err().kind(),
            ErrorKind::Timeout
        );

        let second_completion = queue.reap_with(|| Ok(Some(pointers[1]))).unwrap().unwrap();
        assert_eq!(second_completion.id, second);
        assert_eq!(second_completion.data, vec![2, 2, 2, 2, 2]);
        assert_eq!(second_completion.result, Ok(5));
        assert_eq!(queue.pending_count(), 0);
    }

    #[test]
    fn completion_wins_when_cancel_reports_already_completed() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![4, 5, 6])
            .unwrap();
        queue.mark_submitted(id).unwrap();

        assert_eq!(
            queue
                .cancel_with(id, |_| Err(std::io::Error::from_raw_os_error(libc::ENOENT)))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        assert_eq!(queue.state(id), Some(UrbState::Submitted));

        let pointer = queue.transfers.get(&id).unwrap().urb.as_ref().get_ref()
            as *const super::UsbDevFsUrb as usize;
        let native = queue.transfers.get_mut(&id).unwrap().urb.as_mut().get_mut();
        native.status = 0;
        native.actual_length = 3;

        let completion = queue.reap_with(|| Ok(Some(pointer))).unwrap().unwrap();
        assert_eq!(completion.id, id);
        assert_eq!(completion.result, Ok(3));
        assert!(!completion.cancellation_requested);
        assert_eq!(completion.data, vec![4, 5, 6]);
        assert_eq!(queue.pending_count(), 0);
    }

    #[test]
    fn successful_completion_remains_authoritative_after_cancel_request() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![4, 5, 6, 7])
            .unwrap();
        queue.mark_submitted(id).unwrap();
        queue.request_cancel(id).unwrap();

        let completion = queue.complete(id, 0, 3).unwrap();
        assert!(completion.cancellation_requested);
        assert_eq!(completion.result, Ok(3));
        assert_eq!(completion.actual_length, 3);
        assert_eq!(completion.data, vec![4, 5, 6, 7]);
        assert_eq!(queue.pending_count(), 0);
    }

    #[test]
    fn stress_reaps_many_inflight_transfers_without_crossing_ownership() {
        let mut queue = UrbQueue::new();
        let mut submitted = Vec::new();

        for index in 0..128usize {
            let length = 8 + index % 17;
            let byte = index as u8;
            let id = queue
                .prepare(
                    if index % 2 == 0 { 0x81 } else { 0x82 },
                    if index % 2 == 0 {
                        EndpointTransferType::Bulk
                    } else {
                        EndpointTransferType::Interrupt
                    },
                    vec![byte; length],
                )
                .unwrap();
            queue.mark_submitted(id).unwrap();
            let cancellation_requested = index % 3 == 0;
            if cancellation_requested {
                queue.request_cancel(id).unwrap();
            }

            let pointer = queue.transfers.get(&id).unwrap().urb.as_ref().get_ref()
                as *const super::UsbDevFsUrb as usize;
            let transfer = queue.transfers.get_mut(&id).unwrap();
            let native = transfer.urb.as_mut().get_mut();
            native.status = if index % 11 == 0 {
                -libc::ETIMEDOUT
            } else {
                0
            };
            native.actual_length = (length - 1) as i32;
            submitted.push((id, pointer, byte, length, cancellation_requested));
        }

        assert_eq!(queue.pending_count(), 128);
        submitted.reverse();

        for (id, pointer, byte, length, cancellation_requested) in submitted {
            let completion = queue.reap_with(|| Ok(Some(pointer))).unwrap().unwrap();
            assert_eq!(completion.id, id);
            assert_eq!(completion.data, vec![byte; length]);
            assert_eq!(completion.actual_length, length - 1);
            assert_eq!(completion.cancellation_requested, cancellation_requested);
            if id.get() % 11 == 1 {
                assert_eq!(completion.result.unwrap_err().kind(), ErrorKind::Timeout);
            } else {
                assert_eq!(completion.result, Ok(length - 1));
            }
        }

        assert_eq!(queue.pending_count(), 0);
    }

    #[test]
    fn reaping_valid_owned_pointer_returns_completion_once() {
        let mut queue = UrbQueue::new();
        let id = queue
            .prepare(0x81, EndpointTransferType::Bulk, vec![0; 8])
            .unwrap();
        queue.mark_submitted(id).unwrap();
        let pointer = queue.transfers.get(&id).unwrap().urb.as_ref().get_ref()
            as *const super::UsbDevFsUrb as usize;
        let native = queue.transfers.get_mut(&id).unwrap().urb.as_mut().get_mut();
        native.status = 0;
        native.actual_length = 6;

        let completion = queue.reap_with(|| Ok(Some(pointer))).unwrap().unwrap();
        assert_eq!(completion.id, id);
        assert_eq!(completion.actual_length, 6);
        assert_eq!(completion.result, Ok(6));
        assert_eq!(queue.pending_count(), 0);
        assert_eq!(
            queue.reap_with(|| Ok(Some(pointer))).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}
