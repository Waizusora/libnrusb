//! Experimental Linux USBFS device discovery and handle ownership.
//!
//! This crate implements sysfs-based enumeration, owned USBFS handles, synchronous
//! control, bulk, interrupt, configuration, and interface operations, plus
//! device-handle-integrated asynchronous bulk and interrupt USBFS URBs. Isochronous
//! transfers and physical hardware validation remain outstanding.

#![cfg(target_os = "linux")]
#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub mod urb;
mod usbfs;

pub use urb::{usbfs_urb_abi_size, UrbCompletion, UrbId, UrbQueue, UrbRequestInfo, UrbState};

pub use usbfs::{
    ControlRequest, USB_DESCRIPTOR_CONFIGURATION, USB_DESCRIPTOR_DEVICE, USB_DIRECTION_IN,
    USB_REQUEST_GET_DESCRIPTOR,
};

use nrusb_core::{
    parse_device_descriptor, BackendId, DeviceId, DeviceInfo, DeviceSpeed, EndpointTransferType,
    ErrorKind, UsbError,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ActiveEndpoint {
    interface_number: u8,
    alternate_setting: u8,
    address: u8,
    transfer_type: EndpointTransferType,
}

/// Backend identity used by Linux USBFS device snapshots.
pub const LINUX_USBFS_BACKEND_ID: BackendId = BackendId::new("linux-usbfs");

static NEXT_DEVICE_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Linux USBFS discovery backend.
///
/// The backend retains a mapping from the most recently enumerated device
/// snapshots to their device nodes. A subsequent successful enumeration
/// replaces that mapping, so older snapshots are no longer accepted by open.
#[derive(Debug)]
pub struct LinuxUsbfsBackend {
    sysfs_root: PathBuf,
    device_root: PathBuf,
    devices: Mutex<HashMap<u128, PathBuf>>,
}

impl Default for LinuxUsbfsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxUsbfsBackend {
    /// Creates a backend using the standard Linux sysfs and USB device paths.
    #[must_use]
    pub fn new() -> Self {
        Self::with_roots("/sys/bus/usb/devices", "/dev/bus/usb")
    }

    /// Creates a backend with explicit roots.
    ///
    /// This is useful for isolated tests and controlled Linux environments.
    /// Production callers should normally use new.
    #[must_use]
    pub fn with_roots(sysfs_root: impl Into<PathBuf>, device_root: impl Into<PathBuf>) -> Self {
        Self {
            sysfs_root: sysfs_root.into(),
            device_root: device_root.into(),
            devices: Mutex::new(HashMap::new()),
        }
    }

    /// Enumerates devices currently represented by Linux USB sysfs.
    ///
    /// Device nodes are not opened during enumeration. Devices that disappear
    /// while their sysfs metadata is being read are skipped; malformed device
    /// descriptors or other I/O failures are returned as errors.
    pub fn enumerate(&self) -> Result<Vec<DeviceInfo>, UsbError> {
        let entries = fs::read_dir(&self.sysfs_root).map_err(map_io_error)?;
        let mut discovered = Vec::new();
        let mut new_devices = HashMap::new();

        for entry in entries {
            let entry = entry.map_err(map_io_error)?;
            let sysfs_device = entry.path();

            let bus_number = match read_number::<u8>(&sysfs_device.join("busnum")) {
                Ok(value) => value,
                Err(error) if error.kind() == ErrorKind::NoDevice => continue,
                Err(error) => return Err(error),
            };
            let device_number = match read_number::<u8>(&sysfs_device.join("devnum")) {
                Ok(value) => value,
                Err(error) if error.kind() == ErrorKind::NoDevice => continue,
                Err(error) => return Err(error),
            };

            let descriptor = match read_device_descriptor(&sysfs_device.join("descriptors")) {
                Ok(value) => value,
                Err(error) if error.kind() == ErrorKind::NoDevice => continue,
                Err(error) => return Err(error),
            };

            let speed = read_speed(&sysfs_device.join("speed"));
            let token = next_device_token()?;

            let id = DeviceId::new(LINUX_USBFS_BACKEND_ID, u128::from(token));
            let info = DeviceInfo {
                id,
                descriptor,
                speed,
            };
            let node = self
                .device_root
                .join(format!("{bus_number:03}"))
                .join(format!("{device_number:03}"));

            new_devices.insert(id.opaque(), node);
            discovered.push(info);
        }

        let mut current = self
            .devices
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        *current = new_devices;

        Ok(discovered)
    }

    /// Opens the USB device node associated with a current enumeration snapshot.
    ///
    /// The returned handle owns its file descriptor. A snapshot from another
    /// backend type, or one invalidated by a later enumeration, is rejected.
    pub fn open(&self, device: &DeviceInfo) -> Result<LinuxDeviceHandle, UsbError> {
        if device.id.backend() != LINUX_USBFS_BACKEND_ID {
            return Err(UsbError::new(ErrorKind::InvalidParameter));
        }

        let node = {
            let devices = self
                .devices
                .lock()
                .map_err(|_| UsbError::new(ErrorKind::Backend))?;
            devices
                .get(&device.id.opaque())
                .cloned()
                .ok_or_else(|| UsbError::new(ErrorKind::NoDevice))?
        };

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(node)
            .map_err(map_io_error)?;

        Ok(LinuxDeviceHandle {
            info: *device,
            _file: file,
            urb_queue: Mutex::new(UrbQueue::new()),
            session: Mutex::new(nrusb_core::SessionState::new()),
            active_endpoints: Mutex::new(None),
        })
    }
}

/// An owned open Linux USB device node.
///
/// Dropping this value closes the underlying file descriptor. The native file
/// descriptor is intentionally not exposed by the portable API.
#[derive(Debug)]
pub struct LinuxDeviceHandle {
    info: DeviceInfo,
    _file: File,
    // File must be dropped before the queue: usbfs close synchronously kills outstanding URBs.
    urb_queue: Mutex<UrbQueue>,
    session: Mutex<nrusb_core::SessionState>,
    active_endpoints: Mutex<Option<Vec<ActiveEndpoint>>>,
}

impl LinuxDeviceHandle {
    /// Returns the immutable device snapshot used to open this handle.
    #[must_use]
    pub const fn device_info(&self) -> DeviceInfo {
        self.info
    }

    /// Returns metadata for the open device node.
    ///
    /// This can be used to detect some descriptor-level I/O failures, but it
    /// does not guarantee that the physical USB device remains connected.
    pub fn metadata(&self) -> io::Result<fs::Metadata> {
        self._file.metadata()
    }

    pub(crate) fn ensure_no_pending_urbs(&self) -> Result<(), UsbError> {
        let queue = self
            .urb_queue
            .lock()
            .map_err(|_| UsbError::new(ErrorKind::Backend))?;
        if queue.pending_count() == 0 {
            Ok(())
        } else {
            Err(UsbError::new(ErrorKind::Busy))
        }
    }
}

fn next_device_token() -> Result<u64, UsbError> {
    let mut current = NEXT_DEVICE_TOKEN.load(Ordering::Relaxed);
    loop {
        let next = current
            .checked_add(1)
            .ok_or_else(|| UsbError::new(ErrorKind::Backend))?;
        match NEXT_DEVICE_TOKEN.compare_exchange_weak(
            current,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(current),
            Err(observed) => current = observed,
        }
    }
}

fn read_number<T>(path: &Path) -> Result<T, UsbError>
where
    T: std::str::FromStr,
{
    let value = fs::read_to_string(path).map_err(map_io_error)?;
    value
        .trim()
        .parse()
        .map_err(|_| UsbError::new(ErrorKind::InvalidData))
}

fn read_device_descriptor(path: &Path) -> Result<nrusb_core::DeviceDescriptor, UsbError> {
    let mut file = File::open(path).map_err(map_io_error)?;
    let mut bytes = [0_u8; 18];
    file.read_exact(&mut bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            UsbError::new(ErrorKind::InvalidData)
        } else {
            map_io_error(error)
        }
    })?;
    parse_device_descriptor(&bytes).map_err(|_| UsbError::new(ErrorKind::InvalidData))
}

fn read_speed(path: &Path) -> DeviceSpeed {
    match fs::read_to_string(path).ok().as_deref().map(str::trim) {
        Some("1.5") => DeviceSpeed::Low,
        Some("12") => DeviceSpeed::Full,
        Some("480") => DeviceSpeed::High,
        Some("5000") => DeviceSpeed::Super,
        Some("10000" | "20000" | "40000") => DeviceSpeed::SuperPlus,
        _ => DeviceSpeed::Unknown,
    }
}

fn map_io_error(error: io::Error) -> UsbError {
    let kind = match error.kind() {
        io::ErrorKind::PermissionDenied => ErrorKind::AccessDenied,
        io::ErrorKind::NotFound => ErrorKind::NoDevice,
        io::ErrorKind::WouldBlock => ErrorKind::Busy,
        io::ErrorKind::InvalidInput => ErrorKind::InvalidParameter,
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => ErrorKind::InvalidData,
        _ => ErrorKind::Io,
    };
    UsbError::new(kind)
}

#[cfg(test)]
mod tests {
    use super::{LinuxUsbfsBackend, LINUX_USBFS_BACKEND_ID};
    use nrusb_core::{BackendId, DeviceId, ErrorKind};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

    struct Fixture {
        root: PathBuf,
        backend: LinuxUsbfsBackend,
    }

    impl Fixture {
        fn new() -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("nrusb-linux-test-{}-{id}", std::process::id()));
            let sysfs = root.join("sysfs");
            let dev = root.join("dev");
            let device_sysfs = sysfs.join("1-1");
            let device_node = dev.join("001").join("002");

            fs::create_dir_all(&device_sysfs).unwrap();
            fs::create_dir_all(device_node.parent().unwrap()).unwrap();

            fs::write(device_sysfs.join("busnum"), "1\n").unwrap();
            fs::write(device_sysfs.join("devnum"), "2\n").unwrap();
            fs::write(device_sysfs.join("speed"), "480\n").unwrap();
            fs::write(
                device_sysfs.join("descriptors"),
                [
                    18, 1, 0, 2, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 1, 2, 3, 1,
                ],
            )
            .unwrap();
            fs::write(device_node, b"").unwrap();

            Self {
                root,
                backend: LinuxUsbfsBackend::with_roots(sysfs, dev),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn enumerates_device_metadata_from_sysfs() {
        let fixture = Fixture::new();
        let devices = fixture.backend.enumerate().unwrap();

        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id.backend(), LINUX_USBFS_BACKEND_ID);
        assert_eq!(devices[0].descriptor.vendor_id, 0x1234);
        assert_eq!(devices[0].descriptor.product_id, 0x5678);
        assert_eq!(devices[0].speed, nrusb_core::DeviceSpeed::High);
    }

    #[test]
    fn opens_device_node_and_owns_file_descriptor() {
        let fixture = Fixture::new();
        let devices = fixture.backend.enumerate().unwrap();
        let handle = fixture.backend.open(&devices[0]).unwrap();

        assert_eq!(handle.device_info(), devices[0]);
        assert!(handle.metadata().is_ok());
    }

    #[test]
    fn rejects_snapshot_from_another_backend() {
        let fixture = Fixture::new();
        let foreign = nrusb_core::DeviceInfo {
            id: DeviceId::new(BackendId::new("foreign"), 1),
            descriptor: nrusb_core::DeviceDescriptor {
                vendor_id: 1,
                product_id: 2,
                device_version: 0x0100,
                class_code: 0,
                subclass_code: 0,
                protocol_code: 0,
                num_configurations: 1,
            },
            speed: nrusb_core::DeviceSpeed::Unknown,
        };

        assert_eq!(
            fixture.backend.open(&foreign).unwrap_err().kind(),
            ErrorKind::InvalidParameter
        );
    }

    #[test]
    fn previous_snapshot_is_invalid_after_successful_reenumeration() {
        let fixture = Fixture::new();
        let devices = fixture.backend.enumerate().unwrap();
        fs::remove_dir_all(fixture.root.join("sysfs/1-1")).unwrap();

        assert!(fixture.backend.enumerate().unwrap().is_empty());
        assert_eq!(
            fixture.backend.open(&devices[0]).unwrap_err().kind(),
            ErrorKind::NoDevice
        );
    }

    #[test]
    fn malformed_device_descriptor_is_rejected() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("sysfs/1-1/descriptors"), [1, 2, 3]).unwrap();

        assert_eq!(
            fixture.backend.enumerate().unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}
