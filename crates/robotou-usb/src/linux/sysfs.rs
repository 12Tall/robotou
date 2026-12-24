use crate::{
    BootIdentity, BootIdentityValue, BusId, DescriptorEvidence, DeviceIncarnation, InterfaceDriver,
    KernelObjectIdentity, Safety, SysfsRead, UsbDevice, UsbError, UsbErrorKind, UsbId,
};
use std::ffi::{CString, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

const ATTRIBUTE_LIMIT: usize = 1024;
const SERIAL_LIMIT: usize = 256;

type ReadHook = dyn Fn(&Path) + Send + Sync;
type FaultHook = dyn Fn(&Path) -> Option<i32> + Send + Sync;
#[cfg(test)]
pub(crate) type OpenEffectHook = dyn Fn(&Path, i32, bool) + Send + Sync;

/// The approved fixed boot-id provider. Inventory itself remains confined to `/sys`.
#[derive(Debug, Default)]
pub struct SystemBootIdentity;

impl BootIdentity for SystemBootIdentity {
    fn identity(&self) -> BootIdentityValue {
        match fs::read_to_string("/proc/sys/kernel/random/boot_id") {
            Ok(value) if !value.trim().is_empty() => BootIdentityValue::Known(value.trim().into()),
            _ => BootIdentityValue::Uncertain,
        }
    }
}

/// Linux's read-only `/sys/bus/usb/devices` inventory.
#[derive(Clone)]
pub struct LinuxSysfs {
    pub(crate) bus_root: PathBuf,
    pub(crate) device_root: PathBuf,
    pub(crate) sys_root: PathBuf,
    boot: BootIdentityValue,
    read_hook: Option<Arc<ReadHook>>,
    lookup_hook: Option<Arc<ReadHook>>,
    read_fault_hook: Option<Arc<FaultHook>>,
    #[cfg(test)]
    open_effect_hook: Option<Arc<OpenEffectHook>>,
    root_hub_predicate: fn(&str) -> bool,
}

impl LinuxSysfs {
    pub fn new(boot: BootIdentityValue) -> Self {
        Self {
            bus_root: PathBuf::from("/sys/bus/usb/devices"),
            device_root: PathBuf::from("/sys/devices"),
            sys_root: PathBuf::from("/sys"),
            boot,
            read_hook: None,
            lookup_hook: None,
            read_fault_hook: None,
            #[cfg(test)]
            open_effect_hook: None,
            root_hub_predicate: root_hub_name,
        }
    }

    /// Construct a read-only inventory over explicit roots, primarily for fixture tests.
    pub fn with_roots(
        bus_root: impl Into<PathBuf>,
        device_root: impl Into<PathBuf>,
        sys_root: impl Into<PathBuf>,
        boot: BootIdentityValue,
    ) -> Self {
        Self {
            bus_root: bus_root.into(),
            device_root: device_root.into(),
            sys_root: sys_root.into(),
            boot,
            read_hook: None,
            lookup_hook: None,
            read_fault_hook: None,
            #[cfg(test)]
            open_effect_hook: None,
            root_hub_predicate: root_hub_name,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_open_effect_hook(mut self, hook: Arc<OpenEffectHook>) -> Self {
        self.open_effect_hook = Some(hook);
        self
    }

    #[cfg(test)]
    pub fn with_root_hub_predicate(mut self, predicate: fn(&str) -> bool) -> Self {
        self.root_hub_predicate = predicate;
        self
    }

    #[cfg(test)]
    pub fn with_read_hook(mut self, hook: Arc<ReadHook>) -> Self {
        self.read_hook = Some(hook);
        self
    }

    /// Runs after a directory link is looked up but before its target is opened.
    #[cfg(test)]
    pub fn with_lookup_hook(mut self, hook: Arc<ReadHook>) -> Self {
        self.lookup_hook = Some(hook);
        self
    }

    #[cfg(test)]
    pub fn with_read_fault_hook(mut self, hook: Arc<FaultHook>) -> Self {
        self.read_fault_hook = Some(hook);
        self
    }

    fn inventory_inner(&self) -> Result<Vec<UsbDevice>, UsbError> {
        let sys = open_directory_path(&self.sys_root).map_err(inventory_error)?;
        let bus_rel = confined_relative(&self.bus_root, &self.sys_root).map_err(inventory_error)?;
        let device_rel =
            confined_relative(&self.device_root, &self.sys_root).map_err(inventory_error)?;
        let bus = open_relative_directory(&sys, &bus_rel).map_err(inventory_error)?;
        let device_root = open_relative_directory(&sys, &device_rel).map_err(inventory_error)?;
        let usb_bus =
            open_relative_directory(&sys, Path::new("bus/usb")).map_err(inventory_error)?;
        let drivers =
            open_relative_directory(&sys, Path::new("bus/usb/drivers")).map_err(inventory_error)?;

        let entries = directory_names(&bus).map_err(inventory_error)?;
        let mut devices = Vec::new();
        for name_os in &entries {
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if (self.root_hub_predicate)(name) {
                // Root hubs are inspected by fixtures as otherwise valid entries, but are never
                // represented by BusId or exposed to callers.
                let _ = self.open_entry(&bus, &device_root, &device_rel, name, &sys, &usb_bus);
                continue;
            }
            let Ok(busid) = BusId::parse(name) else {
                continue;
            };
            let Ok(opened) = self.open_entry(&bus, &device_root, &device_rel, name, &sys, &usb_bus)
            else {
                continue;
            };
            let Some(inspection) = self.inspect_device(
                &entries,
                &bus,
                &device_rel,
                &sys,
                &usb_bus,
                &drivers,
                busid,
                opened,
            ) else {
                continue;
            };
            devices.push(inspection.device);
        }
        Ok(devices)
    }

    pub(crate) fn pin_device(&self, busid: &BusId) -> Result<PinnedDevice, UsbError> {
        let device = self
            .inventory_inner()?
            .into_iter()
            .find(|device| &device.busid == busid)
            .ok_or_else(|| UsbError::new(UsbErrorKind::DeviceGone, "USB device is not present"))?;
        let sys = open_directory_path(&self.sys_root).map_err(inventory_error)?;
        let bus_rel = confined_relative(&self.bus_root, &self.sys_root).map_err(inventory_error)?;
        let device_rel =
            confined_relative(&self.device_root, &self.sys_root).map_err(inventory_error)?;
        let bus = open_relative_directory(&sys, &bus_rel).map_err(inventory_error)?;
        let device_root = open_relative_directory(&sys, &device_rel).map_err(inventory_error)?;
        let usb_bus =
            open_relative_directory(&sys, Path::new("bus/usb")).map_err(inventory_error)?;
        let opened = self
            .open_entry(
                &bus,
                &device_root,
                &device_rel,
                busid.as_str(),
                &sys,
                &usb_bus,
            )
            .map_err(|error| {
                UsbError::new(
                    UsbErrorKind::DeviceGone,
                    format!("cannot pin USB device: {}", error.reason()),
                )
            })?;
        let metadata = opened.directory.metadata().map_err(inventory_error)?;
        let object = KernelObjectIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        if object != device.incarnation.kernel_object {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB device changed while it was being pinned",
            ));
        }
        Ok(PinnedDevice {
            directory: opened.directory,
            relative: opened.relative,
            incarnation: device.incarnation,
        })
    }

    fn inspect_pinned_device(&self, pinned: &PinnedDevice) -> Result<DeviceInspection, UsbError> {
        let sys = open_directory_path(&self.sys_root).map_err(inventory_error)?;
        let bus_rel = confined_relative(&self.bus_root, &self.sys_root).map_err(inventory_error)?;
        let device_rel =
            confined_relative(&self.device_root, &self.sys_root).map_err(inventory_error)?;
        let bus = open_relative_directory(&sys, &bus_rel).map_err(inventory_error)?;
        let device_root = open_relative_directory(&sys, &device_rel).map_err(inventory_error)?;
        let usb_bus =
            open_relative_directory(&sys, Path::new("bus/usb")).map_err(inventory_error)?;
        let drivers =
            open_relative_directory(&sys, Path::new("bus/usb/drivers")).map_err(inventory_error)?;
        let entries = directory_names(&bus).map_err(inventory_error)?;
        let opened = OpenedEntry {
            directory: pinned.directory.try_clone().map_err(inventory_error)?,
            relative: pinned.relative.clone(),
        };
        let device = self
            .inspect_device(
                &entries,
                &bus,
                &device_rel,
                &sys,
                &usb_bus,
                &drivers,
                pinned.incarnation.busid.clone(),
                opened,
            )
            .ok_or_else(|| {
                UsbError::new(
                    UsbErrorKind::DeviceGone,
                    "USB device disappeared during binding inspection",
                )
            })?;
        if device.device.incarnation != pinned.incarnation {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB device changed during binding inspection",
            ));
        }

        // The binding observation above came from the pinned object. Re-open the current bus
        // entry only to prove that the same object still occupies this busid after those reads.
        let current = self
            .open_entry(
                &bus,
                &device_root,
                &device_rel,
                pinned.incarnation.busid.as_str(),
                &sys,
                &usb_bus,
            )
            .map_err(|error| {
                UsbError::new(
                    UsbErrorKind::DeviceGone,
                    format!(
                        "USB device changed after binding inspection: {}",
                        error.reason()
                    ),
                )
            })?;
        let metadata = current.directory.metadata().map_err(inventory_error)?;
        let current_object = KernelObjectIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        if current_object != pinned.incarnation.kernel_object {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB device was replaced during binding inspection",
            ));
        }
        Ok(device)
    }

    pub(crate) fn revalidate_incarnation(
        &self,
        pinned: &PinnedDevice,
    ) -> Result<DeviceIncarnation, UsbError> {
        revalidate_incarnation(self, pinned)
    }

    fn open_entry(
        &self,
        bus: &File,
        device_root: &File,
        device_rel: &Path,
        name: &str,
        sys: &File,
        usb_bus: &File,
    ) -> Result<OpenedEntry, EntryError> {
        let target = read_link_at(bus, name).map_err(EntryError::Io)?;
        let target_rel = resolve_link_target(&self.sys_root, Path::new("bus/usb/devices"), &target)
            .ok_or(EntryError::Outside)?;
        let relative_to_devices = target_rel
            .strip_prefix(device_rel)
            .map_err(|_| EntryError::Outside)?;
        if let Some(hook) = self.lookup_hook.as_ref() {
            hook(&self.sys_root.join(&target_rel));
        }
        let directory =
            open_relative_directory(device_root, relative_to_devices).map_err(EntryError::Io)?;
        if !valid_subsystem(&directory, &target_rel, &self.sys_root, sys, usb_bus) {
            return Err(EntryError::Unsafe);
        }
        Ok(OpenedEntry {
            directory,
            relative: target_rel,
        })
    }

    fn open_interface_entry(
        &self,
        bus: &File,
        device: &OpenedEntry,
        name: &str,
        sys: &File,
        usb_bus: &File,
    ) -> Result<OpenedEntry, EntryError> {
        let target = read_link_at(bus, name).map_err(EntryError::Io)?;
        let target_rel = resolve_link_target(&self.sys_root, Path::new("bus/usb/devices"), &target)
            .ok_or(EntryError::Outside)?;
        if target_rel != device.relative.join(name) {
            return Err(EntryError::Outside);
        }
        if let Some(hook) = self.lookup_hook.as_ref() {
            hook(&self.sys_root.join(&target_rel));
        }
        // Open through the pinned device descriptor. It is the actual traversal parent whose
        // object identity establishes membership; no second pathname lookup is compared.
        let directory =
            open_relative_directory(&device.directory, Path::new(name)).map_err(EntryError::Io)?;
        if !valid_subsystem(&directory, &target_rel, &self.sys_root, sys, usb_bus) {
            return Err(EntryError::Unsafe);
        }
        Ok(OpenedEntry {
            directory,
            relative: target_rel,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn inspect_device(
        &self,
        entries: &[OsString],
        bus: &File,
        device_rel: &Path,
        sys: &File,
        usb_bus: &File,
        drivers: &File,
        busid: BusId,
        opened: OpenedEntry,
    ) -> Option<DeviceInspection> {
        let path = self.sys_root.join(&opened.relative);
        let mut unknown = Vec::new();
        let vendor = required_u16_hex(self, &opened.directory, &path, "idVendor", &mut unknown)?;
        let product_id =
            required_u16_hex(self, &opened.directory, &path, "idProduct", &mut unknown)?;
        let busnum = required_u16_decimal(self, &opened.directory, &path, "busnum", &mut unknown)?;
        let devnum = required_u16_decimal(self, &opened.directory, &path, "devnum", &mut unknown)?;
        let id = UsbId {
            vendor: vendor.unwrap_or_default(),
            product: product_id.unwrap_or_default(),
        };

        let device_class =
            optional_hex_u8(self, &opened.directory, &path, "bDeviceClass", &mut unknown)?;
        let bcd_device =
            optional_hex_u16(self, &opened.directory, &path, "bcdDevice", &mut unknown)?;
        let configuration_count = optional_decimal_u8(
            self,
            &opened.directory,
            &path,
            "bNumConfigurations",
            &mut unknown,
        )?;
        let driver = read_driver(
            &opened.directory,
            &opened.relative,
            &self.sys_root,
            sys,
            drivers,
            &mut unknown,
        );

        let mut interfaces = Vec::new();
        let prefix = format!("{busid}:");
        for interface_name_os in entries {
            let Some(interface_name) = interface_name_os.to_str() else {
                continue;
            };
            if !interface_name.starts_with(&prefix) {
                continue;
            }
            let interface =
                match self.open_interface_entry(bus, &opened, interface_name, sys, usb_bus) {
                    Ok(interface) => interface,
                    Err(error) => {
                        unknown.push(format!(
                            "cannot inspect interface {interface_name}: {}",
                            error.reason()
                        ));
                        continue;
                    }
                };
            let interface_path = self.sys_root.join(&interface.relative);
            let class = optional_hex_u8(
                self,
                &interface.directory,
                &interface_path,
                "bInterfaceClass",
                &mut unknown,
            )?;
            let interface_driver = read_driver(
                &interface.directory,
                &interface.relative,
                &self.sys_root,
                sys,
                drivers,
                &mut unknown,
            );
            interfaces.push(InterfaceDriver {
                interface: interface_name.to_owned(),
                class,
                driver: interface_driver,
            });
        }
        interfaces.sort_by(|left, right| left.interface.cmp(&right.interface));

        if device_class == Some(0x09)
            || interfaces
                .iter()
                .any(|interface| interface.class == Some(0x09))
        {
            return None;
        }

        let serial_bytes = optional_bytes(self, &opened.directory, &path, "serial", &mut unknown)?;
        let (serial_raw, serial_truncated) = match serial_bytes {
            Some(mut bytes) => {
                let truncated = bytes.len() > SERIAL_LIMIT;
                bytes.truncate(SERIAL_LIMIT);
                ((!bytes.is_empty()).then_some(bytes), truncated)
            }
            None => (None, false),
        };
        let serial_display = serial_raw.as_deref().and_then(display_text);
        let product = optional_display(self, &opened.directory, &path, "product", &mut unknown)?;
        let manufacturer =
            optional_display(self, &opened.directory, &path, "manufacturer", &mut unknown)?;

        let final_bus =
            required_u16_decimal(self, &opened.directory, &path, "busnum", &mut unknown)?;
        let final_device =
            required_u16_decimal(self, &opened.directory, &path, "devnum", &mut unknown)?;
        if final_bus != busnum || final_device != devnum {
            return None;
        }

        let metadata = opened.directory.metadata().ok()?;
        let incomplete_reason = (!unknown.is_empty()).then(|| unknown.join("; "));
        let safety = if driver.as_deref() == Some("usbip-host") {
            Safety::ForeignExport
        } else if let Some(reason) = &incomplete_reason {
            Safety::Unknown(reason.clone())
        } else {
            Safety::Eligible
        };
        Some(DeviceInspection {
            device: UsbDevice {
                busid: busid.clone(),
                busnum: busnum.unwrap_or_default(),
                devnum: devnum.unwrap_or_default(),
                id,
                product,
                manufacturer,
                serial_display,
                device_class,
                driver,
                interfaces,
                safety,
                incarnation: DeviceIncarnation {
                    boot: self.boot.clone(),
                    topology_path: opened
                        .relative
                        .strip_prefix(device_rel)
                        .unwrap_or(&opened.relative)
                        .to_string_lossy()
                        .into_owned(),
                    busid,
                    busnum: busnum.unwrap_or_default(),
                    devnum: devnum.unwrap_or_default(),
                    id,
                    serial: serial_raw,
                    serial_truncated,
                    descriptors: DescriptorEvidence {
                        bcd_device: bcd_device.unwrap_or_default(),
                        device_class: device_class.unwrap_or_default(),
                        configuration_count: configuration_count.unwrap_or_default(),
                    },
                    kernel_object: KernelObjectIdentity {
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    },
                },
            },
            incomplete_reason,
        })
    }
}

struct DeviceInspection {
    device: UsbDevice,
    incomplete_reason: Option<String>,
}

impl SysfsRead for LinuxSysfs {
    fn inventory(&self) -> Result<Vec<UsbDevice>, UsbError> {
        self.inventory_inner()
    }

    fn snapshot(&self, busid: &BusId) -> Result<crate::DriverSnapshot, UsbError> {
        let pinned = self.pin_device(busid)?;
        self.revalidate_incarnation(&pinned)?;
        let inspection = self.inspect_pinned_device(&pinned)?;
        if let Some(reason) = inspection.incomplete_reason {
            return Err(UsbError::new(
                UsbErrorKind::Unavailable,
                format!("USB bindings could not be inspected completely: {reason}"),
            ));
        }
        let device = inspection.device;
        if device.interfaces.len() > crate::MAX_INTERFACES_PER_DEVICE {
            return Err(UsbError::new(
                UsbErrorKind::Unavailable,
                "USB device has too many interfaces for a complete snapshot",
            ));
        }
        Ok(crate::DriverSnapshot {
            busid: Some(device.busid),
            device_driver: device.driver,
            interfaces: device.interfaces,
        })
    }
}

#[derive(Debug)]
pub(crate) struct PinnedDevice {
    pub(crate) directory: File,
    pub(crate) relative: PathBuf,
    pub(crate) incarnation: DeviceIncarnation,
}

pub(crate) fn revalidate_incarnation(
    sysfs: &LinuxSysfs,
    pinned: &PinnedDevice,
) -> Result<DeviceIncarnation, UsbError> {
    let metadata = pinned.directory.metadata().map_err(inventory_error)?;
    let pinned_object = KernelObjectIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    if pinned_object != pinned.incarnation.kernel_object {
        return Err(UsbError::new(
            UsbErrorKind::IncarnationChanged,
            "pinned USB kernel object changed",
        ));
    }
    let current = sysfs
        .inventory_inner()?
        .into_iter()
        .find(|device| device.busid == pinned.incarnation.busid)
        .ok_or_else(|| UsbError::new(UsbErrorKind::DeviceGone, "USB device is not present"))?
        .incarnation;
    if current != pinned.incarnation {
        return Err(UsbError::new(
            UsbErrorKind::IncarnationChanged,
            "USB device incarnation changed",
        ));
    }
    Ok(current)
}

struct OpenedEntry {
    directory: File,
    relative: PathBuf,
}

#[derive(Debug)]
enum EntryError {
    Io(io::Error),
    Outside,
    Unsafe,
}

impl EntryError {
    fn reason(&self) -> String {
        match self {
            Self::Io(error) => error.to_string(),
            Self::Outside => "entry escapes the USB device tree".into(),
            Self::Unsafe => "entry has an invalid subsystem link".into(),
        }
    }
}

fn inventory_error(error: io::Error) -> UsbError {
    UsbError::new(
        UsbErrorKind::Inventory,
        format!("cannot inspect USB sysfs: {error}"),
    )
}

fn confined_relative(path: &Path, root: &Path) -> io::Result<PathBuf> {
    path.strip_prefix(root)
        .map(Path::to_path_buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "sysfs root escapes /sys"))
}

fn open_directory_path(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}

fn open_relative_directory(root: &File, path: &Path) -> io::Result<File> {
    let mut current = root.try_clone()?;
    for component in path.components() {
        let Component::Normal(component) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe sysfs path component",
            ));
        };
        let name = CString::new(component.as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in sysfs path"))?;
        // SAFETY: current is a live directory descriptor and name is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_DIRECTORY,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new owned descriptor.
        current = unsafe { File::from_raw_fd(fd) };
    }
    Ok(current)
}

fn directory_names(directory: &File) -> io::Result<Vec<OsString>> {
    // `/proc/self/fd/N` names the already-open directory object; entry resolution still uses
    // readlinkat/openat on the retained descriptor below.
    let mut entries = fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect::<Vec<_>>();
    entries.sort();
    Ok(entries)
}

fn read_link_at(directory: &File, name: &str) -> io::Result<PathBuf> {
    let name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in entry name"))?;
    let mut buffer = vec![0_u8; libc::PATH_MAX as usize + 1];
    // SAFETY: arguments point to valid storage; readlinkat does not NUL-terminate.
    let length = unsafe {
        libc::readlinkat(
            directory.as_raw_fd(),
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if length < 0 {
        return Err(io::Error::last_os_error());
    }
    buffer.truncate(length as usize);
    use std::os::unix::ffi::OsStringExt;
    Ok(PathBuf::from(OsString::from_vec(buffer)))
}

fn resolve_link_target(sys_root: &Path, parent_rel: &Path, target: &Path) -> Option<PathBuf> {
    let combined = if target.is_absolute() {
        target.strip_prefix(sys_root).ok()?.to_path_buf()
    } else {
        parent_rel.join(target)
    };
    normalize_relative(&combined)
}

fn normalize_relative(path: &Path) -> Option<PathBuf> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => result.push(value),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(result)
}

fn valid_subsystem(
    directory: &File,
    object_rel: &Path,
    sys_root: &Path,
    sys: &File,
    usb_bus: &File,
) -> bool {
    let Ok(target) = read_link_at(directory, "subsystem") else {
        return false;
    };
    let Some(target_rel) = resolve_link_target(sys_root, object_rel, &target) else {
        return false;
    };
    target_rel == Path::new("bus/usb")
        && open_relative_directory(sys, &target_rel)
            .is_ok_and(|opened| same_object(&opened, usb_bus))
}

fn same_object(left: &File, right: &File) -> bool {
    left.metadata()
        .and_then(|left_meta| {
            right.metadata().map(|right_meta| {
                left_meta.dev() == right_meta.dev() && left_meta.ino() == right_meta.ino()
            })
        })
        .unwrap_or(false)
}

#[derive(Debug)]
enum AttrError {
    Missing,
    Gone,
    Unsafe(String),
}

fn read_attribute(
    owner: &LinuxSysfs,
    directory: &File,
    directory_path: &Path,
    name: &str,
) -> Result<Vec<u8>, AttrError> {
    let display_path = directory_path.join(name);
    if let Some(hook) = owner.read_hook.as_ref() {
        hook(&display_path);
    }
    let name = CString::new(name).expect("fixed sysfs attribute name");
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    #[cfg(test)]
    if let Some(hook) = owner.open_effect_hook.as_ref() {
        // Inventory validates the descriptor type only after this open.
        hook(&display_path, flags, true);
    }
    // SAFETY: directory is an owned directory fd; name is NUL-terminated; returned fd is owned.
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Err(AttrError::Missing)
        } else if disappeared(&error) {
            Err(AttrError::Gone)
        } else {
            Err(AttrError::Unsafe(error.to_string()))
        };
    }
    // SAFETY: openat returned a new owned descriptor.
    let mut file = unsafe { File::from_raw_fd(fd) };
    if let Some(code) = owner
        .read_fault_hook
        .as_ref()
        .and_then(|hook| hook(&display_path))
    {
        return Err(classify_attribute_error(&io::Error::from_raw_os_error(
            code,
        )));
    }
    let metadata = file
        .metadata()
        .map_err(|error| classify_attribute_error(&error))?;
    if !metadata.file_type().is_file() {
        return Err(AttrError::Unsafe("attribute is not a regular file".into()));
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take((ATTRIBUTE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| classify_attribute_error(&error))?;
    Ok(bytes)
}

fn classify_attribute_error(error: &io::Error) -> AttrError {
    if disappeared(error) {
        AttrError::Gone
    } else {
        AttrError::Unsafe(error.to_string())
    }
}

fn disappeared(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| [libc::ENODEV, libc::ENOENT, libc::ESTALE, libc::ENXIO].contains(&code))
}

fn required_u16_hex(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
) -> Option<Option<u16>> {
    required_value(owner, dir, path, name, unknown, parse_hex_u16)
}

fn required_u16_decimal(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
) -> Option<Option<u16>> {
    required_value(owner, dir, path, name, unknown, parse_decimal_u16)
}

fn required_value<T>(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
    parse: impl Fn(Vec<u8>) -> Option<T>,
) -> Option<Option<T>> {
    match read_attribute(owner, dir, path, name) {
        Ok(bytes) => match parse(bytes) {
            Some(value) => Some(Some(value)),
            None => {
                unknown.push(format!("invalid {name}"));
                Some(None)
            }
        },
        Err(AttrError::Missing | AttrError::Gone) => None,
        Err(error) => {
            unknown.push(attribute_reason(name, error));
            Some(None)
        }
    }
}

fn optional_hex_u8(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
) -> Option<Option<u8>> {
    optional_value(owner, dir, path, name, unknown, parse_hex_u8)
}

fn optional_hex_u16(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
) -> Option<Option<u16>> {
    optional_value(owner, dir, path, name, unknown, parse_hex_u16)
}

fn optional_decimal_u8(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
) -> Option<Option<u8>> {
    optional_value(owner, dir, path, name, unknown, |bytes| {
        parse_text(&bytes).and_then(|text| text.parse().ok())
    })
}

fn optional_value<T>(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
    parse: impl Fn(Vec<u8>) -> Option<T>,
) -> Option<Option<T>> {
    match read_attribute(owner, dir, path, name) {
        Ok(bytes) => match parse(bytes) {
            Some(value) => Some(Some(value)),
            None => {
                unknown.push(format!("invalid {name}"));
                Some(None)
            }
        },
        Err(AttrError::Gone) => None,
        Err(error) => {
            unknown.push(attribute_reason(name, error));
            Some(None)
        }
    }
}

fn optional_bytes(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
) -> Option<Option<Vec<u8>>> {
    match read_attribute(owner, dir, path, name) {
        Ok(bytes) => Some(Some(bytes)),
        Err(AttrError::Missing) => Some(None),
        Err(AttrError::Gone) => None,
        Err(error) => {
            unknown.push(attribute_reason(name, error));
            Some(None)
        }
    }
}

fn optional_display(
    owner: &LinuxSysfs,
    dir: &File,
    path: &Path,
    name: &str,
    unknown: &mut Vec<String>,
) -> Option<Option<String>> {
    optional_bytes(owner, dir, path, name, unknown)
        .map(|bytes| bytes.as_deref().and_then(display_text))
}

fn attribute_reason(name: &str, error: AttrError) -> String {
    match error {
        AttrError::Missing => format!("missing {name}"),
        AttrError::Gone => format!("{name} disappeared"),
        AttrError::Unsafe(reason) => format!("cannot inspect {name}: {reason}"),
    }
}

fn parse_text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok().map(str::trim)
}

fn parse_hex_u16(bytes: Vec<u8>) -> Option<u16> {
    let value = parse_text(&bytes)?;
    (value.len() == 4 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u16::from_str_radix(value, 16).ok())
        .flatten()
}

fn parse_hex_u8(bytes: Vec<u8>) -> Option<u8> {
    let value = parse_text(&bytes)?;
    (value.len() == 2 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u8::from_str_radix(value, 16).ok())
        .flatten()
}

fn parse_decimal_u16(bytes: Vec<u8>) -> Option<u16> {
    parse_text(&bytes)?.parse().ok()
}

fn display_text(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let sanitized = text
        .trim()
        .chars()
        .map(|character| {
            if character.is_control() {
                '\u{fffd}'
            } else {
                character
            }
        })
        .take(256)
        .collect::<String>();
    (!sanitized.is_empty()).then_some(sanitized)
}

fn read_driver(
    directory: &File,
    object_rel: &Path,
    sys_root: &Path,
    _sys: &File,
    drivers: &File,
    unknown: &mut Vec<String>,
) -> Option<String> {
    let target = match read_link_at(directory, "driver") {
        Ok(target) => target,
        // An absent driver link is the kernel's verified representation of an unbound object.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            unknown.push(format!("cannot inspect driver: {error}"));
            return None;
        }
    };
    let Some(target_rel) = resolve_link_target(sys_root, object_rel, &target) else {
        unknown.push("driver link escapes USB drivers".into());
        return None;
    };
    let drivers_rel = Path::new("bus/usb/drivers");
    let Ok(name_path) = target_rel.strip_prefix(drivers_rel) else {
        unknown.push("driver link escapes USB drivers".into());
        return None;
    };
    if name_path.components().count() != 1 {
        unknown.push("invalid driver link".into());
        return None;
    }
    let Some(name) = name_path.file_name().and_then(|value| value.to_str()) else {
        unknown.push("invalid driver name".into());
        return None;
    };
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        unknown.push("invalid driver name".into());
        return None;
    }
    let Ok(opened) = open_relative_directory(drivers, Path::new(name)) else {
        unknown.push("driver target cannot be opened safely".into());
        return None;
    };
    if opened.metadata().is_err() {
        unknown.push("driver target cannot be inspected".into());
        return None;
    }
    Some(name.to_owned())
}

fn root_hub_name(name: &str) -> bool {
    name.strip_prefix("usb")
        .is_some_and(|bus| !bus.is_empty() && bus.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
pub(crate) fn test_root_hub_name(name: &str) -> bool {
    root_hub_name(name)
}

impl LinuxSysfs {
    /// Capture additional wire fields from the pinned sysfs directory. The
    /// caller must have compared this pin with the lease's incarnation.
    pub(super) fn export_attributes(
        &self,
        pin: &PinnedDevice,
    ) -> Result<super::import::Attributes, UsbError> {
        let invalid = || {
            UsbError::new(
                UsbErrorKind::Unavailable,
                "incomplete USB configuration for export",
            )
        };
        let path = self.sys_root.join(&pin.relative);
        let read = |name: &str| {
            let bytes = read_attribute(self, &pin.directory, &path, name).map_err(|_| invalid())?;
            if bytes.len() > 16 || !bytes.is_ascii() {
                return Err(invalid());
            }
            Ok(bytes)
        };
        let decimal = |name: &str| -> Result<u8, UsbError> {
            let bytes = read(name)?;
            let text = parse_text(&bytes).ok_or_else(invalid)?;
            if !text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            text.parse().map_err(|_| invalid())
        };
        let hex = |name: &str| parse_hex_u8(read(name)?).ok_or_else(invalid);
        // The inventory tolerates missing optional attributes for display.
        // They must be present and equal on the wire, even when zero.
        let desc = &pin.incarnation.descriptors;
        if parse_hex_u16(read("bcdDevice")?) != Some(desc.bcd_device)
            || hex("bDeviceClass")? != desc.device_class
            || decimal("bNumConfigurations")? != desc.configuration_count
            || desc.configuration_count == 0
        {
            return Err(invalid());
        }
        let speed = match parse_text(&read("speed")?) {
            Some("1.5") => 1,
            Some("12") => 2,
            Some("480") => 3,
            Some("5000") => 5,
            Some("10000" | "20000") => 6,
            _ => {
                return Err(UsbError::new(
                    UsbErrorKind::Unsupported,
                    "unsupported USB speed",
                ))
            }
        };
        let attributes = super::import::Attributes {
            speed,
            subclass: hex("bDeviceSubClass")?,
            protocol: hex("bDeviceProtocol")?,
            configuration: decimal("bConfigurationValue")?,
            interfaces: decimal("bNumInterfaces")?,
        };
        if attributes.configuration == 0
            || attributes.interfaces == 0
            || usize::from(attributes.interfaces) > crate::MAX_INTERFACES_PER_DEVICE
        {
            return Err(invalid());
        }
        self.revalidate_incarnation(pin)?;
        Ok(attributes)
    }

    pub(super) fn check_export_source(
        &self,
        pin: &PinnedDevice,
        attributes: &super::import::Attributes,
    ) -> Result<(), UsbError> {
        let inspection = self.inspect_pinned_device(pin)?;
        if !inspection.device.attachable()
            || inspection.incomplete_reason.is_some()
            || inspection.device.interfaces.len() != usize::from(attributes.interfaces)
        {
            return Err(UsbError::new(
                UsbErrorKind::Unavailable,
                "USB source is unavailable or has incomplete interfaces",
            ));
        }
        let prefix = format!("{}:{}.", pin.incarnation.busid, attributes.configuration);
        if inspection.device.interfaces.iter().any(|i| {
            i.class.is_none()
                || i.interface
                    .strip_prefix(&prefix)
                    .and_then(|s| s.parse::<u8>().ok())
                    .is_none()
        }) {
            return Err(UsbError::new(
                UsbErrorKind::Unavailable,
                "USB interface configuration changed",
            ));
        }
        Ok(())
    }
}
