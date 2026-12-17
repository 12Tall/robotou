//! Privileged, read-only USB evidence readers.
//!
//! This module deliberately exposes no mutation operation. Production roots are fixed; fixture
//! roots and authority are available only to tests. Every attribute is type-checked before a
//! data-capable open, opened descriptor-relatively without following links, and identity-checked
//! again before it is read.

use crate::{
    BootIdentityValue, BusId, DescriptorEvidence, DeviceIncarnation, DriverSnapshot,
    InterfaceDriver, KernelObjectIdentity, UsbError, UsbErrorKind, UsbId,
    MAX_INTERFACES_PER_DEVICE,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use super::sysfs::{LinuxSysfs, PinnedDevice};

const ATTRIBUTE_LIMIT: usize = 4096;
// Raw descriptor evidence is journaled. Keep enough margin for the complete schema-2 record.
const DESCRIPTOR_LIMIT: usize = 8 * 1024;
const MATCH_LIMIT: usize = 4096;
const MATCH_TOKEN_LIMIT: usize = 128;
const DESCENDANT_LIMIT: usize = 1024;
const DIRECTORY_ENTRY_LIMIT: usize = 4096;
const SYSFS_MAGIC_U64: u64 = 0x6265_6572;
const ATTRIBUTE_FLAGS: i32 =
    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixtureHookPoint {
    ClosingObservation,
    DescendantOpen,
    AttributeDataOpen {
        flags: i32,
        stage: AttributeOpenStage,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttributeOpenStage {
    BeforeTypeCheck,
    AfterTypeCheck,
}

#[cfg(test)]
type FixtureHook = std::sync::Arc<dyn Fn(FixtureHookPoint, &CStr, Option<RawFd>) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsbSpeed {
    Low,
    Full,
    High,
    Super,
    SuperPlus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointEvidence {
    pub address: u8,
    pub attributes: u8,
    pub max_packet_size: u16,
    pub interval: u8,
    /// Linux accepts the ordinary 7-byte and Audio 9-byte endpoint forms.
    pub descriptor_length: u8,
    pub audio_extension: Vec<u8>,
    pub companion: Option<EndpointCompanionEvidence>,
    pub deviations: Vec<EndpointDeviation>,
}

/// Linux-compatible warnings/fixups retained from raw endpoint descriptors.
///
/// The classification follows USB 2.0 §9.6.6 and USB 3.2 §9.6.7: malformed or ambiguous
/// framing is refused, while values for which the Linux USB core warns, clamps, or fixes its
/// parsed copy are recorded for later admission policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointDeviation {
    PacketSizeOutOfRange,
    MultiplierAtWrongSpeed,
    MultiplierAtWrongTransfer,
    AttributesReserved,
    ReservedPacketBits,
    IsochronousUsageReserved,
    IntervalOutOfRange,
    CompanionMaxBurstOutOfRange,
    CompanionControlBurstNonzero,
    CompanionStreamsOutOfRange,
    CompanionMultOutOfRange,
    CompanionReservedBits,
    BytesPerIntervalOutOfRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointCompanionEvidence {
    pub max_burst: u8,
    pub attributes: u8,
    pub bytes_per_interval: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CdcAssociationEvidence {
    pub header_bcd_cdc: Option<u16>,
    pub master_interface: u8,
    pub slave_interfaces: Vec<u8>,
    pub call_management: Option<(u8, u8)>,
    pub acm_capabilities: Option<u8>,
    pub ethernet: Option<CdcEthernetEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CdcEthernetEvidence {
    pub mac_string_index: u8,
    pub statistics: u32,
    pub max_segment_size: u16,
    pub multicast_filters: u16,
    pub power_filters: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IadEvidence {
    pub first_interface: u8,
    pub interface_count: u8,
    pub function_class: u8,
    pub function_subclass: u8,
    pub function_protocol: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootInterfaceDescriptor {
    pub name: String,
    pub configuration_value: u8,
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub alternate_setting: u8,
    pub declared_endpoint_count: u8,
    pub endpoints: Vec<EndpointEvidence>,
    pub declared_cdc_descriptor_count: u8,
    pub cdc_union: Option<CdcAssociationEvidence>,
    pub iad: Option<IadEvidence>,
    pub opaque_descriptors: Vec<OpaqueDescriptorEvidence>,
    pub driver: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpaqueDescriptorEvidence {
    pub descriptor_type: u8,
    pub length: u8,
    pub position: u16,
    pub owning_interface: Option<(u8, u8)>,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigurationEvidence {
    pub value: u8,
    pub declared_interface_count: u8,
    pub total_length: u16,
    pub interfaces: Vec<RootInterfaceDescriptor>,
    pub iads: Vec<IadEvidence>,
    pub opaque_descriptors: Vec<OpaqueDescriptorEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedDriverTarget {
    pub driver: String,
    pub object: KernelObjectIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DescendantKind {
    SysfsObject,
    CharacterNode,
    BlockNode,
    MembershipLink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DescendantRelationship {
    Driver,
    Subsystem,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescendantEvidence {
    pub object: KernelObjectIdentity,
    pub kind: DescendantKind,
    pub rdev: Option<(u32, u32)>,
    pub origin: String,
    pub relationship_kind: DescendantRelationship,
    pub relationship: String,
    pub driver: Option<String>,
    pub target: Option<KernelObjectIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSnapshot {
    pub incarnation: DeviceIncarnation,
    pub drivers: DriverSnapshot,
    pub configuration_value: u8,
    pub interface_count: u8,
    pub device_subclass: u8,
    pub device_protocol: u8,
    pub configuration_count: u8,
    pub speed: UsbSpeed,
    /// Complete raw descriptor stream; all descriptor-level evidence below is derived from it.
    pub descriptors: Vec<u8>,
    pub configurations: Vec<ConfigurationEvidence>,
    pub interfaces: Vec<RootInterfaceDescriptor>,
    pub saved_driver_targets: Vec<SavedDriverTarget>,
    pub declared_descendant_count: u16,
    pub descendant_objects: Vec<DescendantEvidence>,
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
struct RootSnapshotWireRef<'a> {
    incarnation: &'a DeviceIncarnation,
    drivers: &'a DriverSnapshot,
    configuration_value: u8,
    device_subclass: u8,
    device_protocol: u8,
    speed: UsbSpeed,
    descriptors: &'a [u8],
    current_alternates: Vec<(&'a str, u8)>,
    saved_driver_targets: &'a [SavedDriverTarget],
    declared_descendant_count: u16,
    descendant_objects: &'a [DescendantEvidence],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RootSnapshotWire {
    incarnation: DeviceIncarnation,
    drivers: DriverSnapshot,
    configuration_value: u8,
    device_subclass: u8,
    device_protocol: u8,
    speed: UsbSpeed,
    descriptors: Vec<u8>,
    current_alternates: Vec<(String, u8)>,
    saved_driver_targets: Vec<SavedDriverTarget>,
    declared_descendant_count: u16,
    descendant_objects: Vec<DescendantEvidence>,
}

impl Serialize for RootSnapshot {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        RootSnapshotWireRef {
            incarnation: &self.incarnation,
            drivers: &self.drivers,
            configuration_value: self.configuration_value,
            device_subclass: self.device_subclass,
            device_protocol: self.device_protocol,
            speed: self.speed,
            descriptors: &self.descriptors,
            current_alternates: self
                .interfaces
                .iter()
                .filter(|interface| !interface.name.is_empty())
                .map(|interface| (interface.name.as_str(), interface.alternate_setting))
                .collect(),
            saved_driver_targets: &self.saved_driver_targets,
            declared_descendant_count: self.declared_descendant_count,
            descendant_objects: &self.descendant_objects,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RootSnapshot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RootSnapshotWire::deserialize(deserializer)?;
        root_snapshot_from_wire(wire).map_err(serde::de::Error::custom)
    }
}

fn root_snapshot_from_wire(wire: RootSnapshotWire) -> Result<RootSnapshot, UsbError> {
    if wire.descriptors.len() > DESCRIPTOR_LIMIT
        || wire.current_alternates.len() > MAX_INTERFACES_PER_DEVICE
    {
        return Err(unavailable(
            "serialized root snapshot exceeds its evidence budget",
        ));
    }
    let mut prior_alternate = None;
    for (name, alternate) in &wire.current_alternates {
        let (configuration, number) = parse_interface_name(name, &wire.incarnation.busid)?
            .ok_or_else(|| unavailable("serialized current interface name is invalid"))?;
        if configuration != wire.configuration_value
            || prior_alternate.is_some_and(|prior| prior >= (number, *alternate))
        {
            return Err(unavailable(
                "serialized current interfaces are not in canonical numeric order",
            ));
        }
        prior_alternate = Some((number, *alternate));
    }
    let parsed = parse_descriptors(
        &wire.descriptors,
        wire.configuration_value,
        &wire.incarnation,
        wire.device_subclass,
        wire.device_protocol,
        wire.speed,
    )?;
    let mut interfaces = parsed.interfaces;
    for (name, alternate) in &wire.current_alternates {
        let (configuration, number) = parse_interface_name(name, &wire.incarnation.busid)?
            .ok_or_else(|| unavailable("serialized current interface name is invalid"))?;
        if configuration != wire.configuration_value {
            return Err(unavailable(
                "serialized current interface names another configuration",
            ));
        }
        let binding = wire
            .drivers
            .interfaces
            .iter()
            .find(|binding| binding.interface == *name)
            .ok_or_else(|| unavailable("serialized current interface lacks binding evidence"))?;
        let interface = interfaces
            .iter_mut()
            .find(|interface| {
                interface.number == number && interface.alternate_setting == *alternate
            })
            .ok_or_else(|| {
                unavailable("serialized current alternate is absent from descriptors")
            })?;
        if binding.class != Some(interface.class) {
            return Err(unavailable(
                "serialized interface class contradicts descriptors",
            ));
        }
        interface.name.clone_from(name);
        interface.driver.clone_from(&binding.driver);
    }
    if wire.drivers.interfaces.len() != wire.current_alternates.len() {
        return Err(unavailable(
            "serialized current interface set is incomplete",
        ));
    }
    let mut configurations = parsed.configurations;
    configurations
        .iter_mut()
        .find(|configuration| configuration.value == wire.configuration_value)
        .ok_or_else(|| unavailable("serialized active configuration is absent"))?
        .interfaces
        .clone_from(&interfaces);
    let interface_count = u8::try_from(wire.drivers.interfaces.len())
        .map_err(|_| unavailable("serialized interface count is out of range"))?;
    let snapshot = RootSnapshot {
        configuration_count: wire.incarnation.descriptors.configuration_count,
        incarnation: wire.incarnation,
        drivers: wire.drivers,
        configuration_value: wire.configuration_value,
        interface_count,
        device_subclass: wire.device_subclass,
        device_protocol: wire.device_protocol,
        speed: wire.speed,
        descriptors: wire.descriptors,
        configurations,
        interfaces,
        saved_driver_targets: wire.saved_driver_targets,
        declared_descendant_count: wire.declared_descendant_count,
        descendant_objects: wire.descendant_objects,
    };
    validate_root_snapshot(&snapshot)?;
    Ok(snapshot)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsbipStatus {
    Available,
    Used,
    Error,
}

pub fn parse_usbip_status(bytes: &[u8]) -> Result<UsbipStatus, UsbError> {
    if bytes.len() > ATTRIBUTE_LIMIT {
        return Err(unavailable("usbip_status is oversized"));
    }
    match ascii_token(bytes, 1)? {
        b"1" => Ok(UsbipStatus::Available),
        b"2" => Ok(UsbipStatus::Used),
        b"3" => Ok(UsbipStatus::Error),
        _ => Err(unavailable("invalid usbip_status value")),
    }
}

pub fn parse_match_busid(bytes: &[u8]) -> Result<BTreeSet<BusId>, UsbError> {
    if bytes.len() > MATCH_LIMIT {
        return Err(unavailable("match_busid is oversized"));
    }
    if bytes.iter().any(|byte| !byte.is_ascii()) {
        return Err(unavailable("match_busid contains non-ASCII data"));
    }
    let mut result = BTreeSet::new();
    let mut count = 0_usize;
    for token in bytes.split(|byte| byte.is_ascii_whitespace()) {
        if token.is_empty() {
            continue;
        }
        count += 1;
        if count > MATCH_TOKEN_LIMIT {
            return Err(unavailable("match_busid has too many entries"));
        }
        let text = std::str::from_utf8(token)
            .map_err(|_| unavailable("match_busid contains invalid text"))?;
        let busid =
            BusId::parse(text).map_err(|_| unavailable("match_busid contains an invalid busid"))?;
        if !result.insert(busid) {
            return Err(unavailable("match_busid contains a duplicate busid"));
        }
    }
    Ok(result)
}

#[cfg(not(test))]
enum Seal {}
#[cfg(test)]
type Seal = ();

pub struct PrivilegedSysfs {
    seal: Seal,
    sysfs: LinuxSysfs,
    expected_uid: u32,
    boot: BootIdentityValue,
    filesystem_type: Option<u64>,
    #[cfg(test)]
    hook: Option<FixtureHook>,
}

#[cfg(not(test))]
const _: fn(PrivilegedSysfs) -> ! = |value| match value.seal {};

impl PrivilegedSysfs {
    #[cfg(test)]
    pub(crate) fn for_test(
        sys_root: &Path,
        expected_uid: u32,
        boot: crate::BootIdentityValue,
    ) -> Self {
        Self {
            seal: (),
            sysfs: LinuxSysfs::with_roots(
                sys_root.join("bus/usb/devices"),
                sys_root.join("devices"),
                sys_root,
                boot.clone(),
            ),
            expected_uid,
            boot,
            filesystem_type: Some(SYSFS_MAGIC_U64),
            hook: None,
        }
    }

    #[cfg(test)]
    fn with_filesystem_type(mut self, filesystem_type: u64) -> Self {
        self.filesystem_type = Some(filesystem_type);
        self
    }

    #[cfg(test)]
    fn with_hook(mut self, hook: FixtureHook) -> Self {
        let inventory_hook = hook.clone();
        self.sysfs = self.sysfs.with_open_effect_hook(std::sync::Arc::new(
            move |path, flags, before_type_check| {
                let Some(name) = path.file_name() else {
                    return;
                };
                let Ok(name) = CString::new(name.as_encoded_bytes()) else {
                    return;
                };
                inventory_hook(
                    FixtureHookPoint::AttributeDataOpen {
                        flags,
                        stage: if before_type_check {
                            AttributeOpenStage::BeforeTypeCheck
                        } else {
                            AttributeOpenStage::AfterTypeCheck
                        },
                    },
                    &name,
                    None,
                );
            },
        ));
        self.hook = Some(hook);
        self
    }

    pub fn read_root_snapshot(&self, busid: &BusId) -> Result<RootSnapshot, UsbError> {
        let _seal = &self.seal;
        let roots = CheckedRoots::open(self)?;
        let pin = roots.pin_device(busid, &self.boot)?;
        self.read_pinned_with_roots(&roots, &pin)
    }

    #[cfg(test)]
    pub(crate) fn read_pinned_root_snapshot(
        &self,
        pin: &PinnedDevice,
    ) -> Result<RootSnapshot, UsbError> {
        let roots = CheckedRoots::open(self)?;
        self.read_pinned_with_roots(&roots, pin)
    }

    fn read_pinned_with_roots(
        &self,
        roots: &CheckedRoots,
        pin: &PinnedDevice,
    ) -> Result<RootSnapshot, UsbError> {
        roots.check_pin_current(pin)?;
        let snapshot = read_snapshot_from_pin(roots, pin)?;
        #[cfg(test)]
        if let Some(hook) = &self.hook {
            hook(FixtureHookPoint::ClosingObservation, c"", None);
        }
        let closing = read_snapshot_from_pin(roots, pin)?;
        roots.check_pin_current(pin)?;
        if snapshot != closing {
            return Err(unavailable(
                "USB evidence changed during snapshot collection",
            ));
        }
        validate_root_snapshot(&snapshot)?;
        Ok(snapshot)
    }
}

struct CheckedRoots {
    sys: OwnedFd,
    bus_devices: OwnedFd,
    drivers: OwnedFd,
    expected_uid: u32,
    expected_filesystem_type: Option<u64>,
    root_device: libc::dev_t,
    sys_path: PathBuf,
    #[cfg(test)]
    hook: Option<FixtureHook>,
}

impl CheckedRoots {
    fn open(reader: &PrivilegedSysfs) -> Result<Self, UsbError> {
        let sys = open_checked_root(
            &reader.sysfs.sys_root,
            reader.expected_uid,
            reader.filesystem_type,
        )?;
        let bus_devices = open_relative_dir(
            sys.as_raw_fd(),
            Path::new("bus/usb/devices"),
            reader.expected_uid,
            reader.filesystem_type,
        )?;
        let drivers = open_relative_dir(
            sys.as_raw_fd(),
            Path::new("bus/usb/drivers"),
            reader.expected_uid,
            reader.filesystem_type,
        )?;
        let root_device = fstat(sys.as_raw_fd())?.st_dev;
        Ok(Self {
            sys,
            bus_devices,
            drivers,
            expected_uid: reader.expected_uid,
            expected_filesystem_type: reader.filesystem_type,
            root_device,
            sys_path: reader.sysfs.sys_root.clone(),
            #[cfg(test)]
            hook: reader.hook.clone(),
        })
    }

    fn pin_device(
        &self,
        busid: &BusId,
        boot: &BootIdentityValue,
    ) -> Result<PinnedDevice, UsbError> {
        let target = match readlinkat(self.bus_devices.as_raw_fd(), busid.as_str()) {
            Ok(target) => target,
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                return Err(UsbError::new(
                    UsbErrorKind::DeviceGone,
                    "checked USB bus entry is absent",
                ));
            }
            Err(error) => {
                return Err(io_unavailable(
                    "cannot inspect requested USB bus entry",
                    error,
                ))
            }
        };
        let relative = resolve_link(&self.sys_path, Path::new("bus/usb/devices"), &target)
            .ok_or_else(|| unavailable("USB bus entry escapes the checked sysfs root"))?;
        let directory = open_relative_dir(
            self.sys.as_raw_fd(),
            &relative,
            self.expected_uid,
            self.expected_filesystem_type,
        )?;
        verify_usb_membership(directory.as_raw_fd(), &relative, self)?;
        let incarnation =
            read_incarnation(directory.as_raw_fd(), busid, relative.as_path(), boot, self)?;
        let raw = directory.into_raw_fd();
        // SAFETY: ownership of the checked descriptor is transferred to File.
        let directory = unsafe { File::from_raw_fd(raw) };
        Ok(PinnedDevice {
            directory,
            relative,
            incarnation,
        })
    }

    fn check_pin_current(&self, pin: &PinnedDevice) -> Result<(), UsbError> {
        let target = readlinkat(self.bus_devices.as_raw_fd(), pin.incarnation.busid.as_str())
            .map_err(|error| io_unavailable("cannot inspect current USB bus entry", error))?;
        let relative = resolve_link(&self.sys_path, Path::new("bus/usb/devices"), &target)
            .ok_or_else(|| unavailable("USB bus entry escapes the checked sysfs root"))?;
        if relative != pin.relative {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB bus entry no longer names the pinned object",
            ));
        }
        let current = open_relative_dir(
            self.sys.as_raw_fd(),
            &relative,
            self.expected_uid,
            self.expected_filesystem_type,
        )?;
        let current_identity = identity(current.as_raw_fd())?;
        if current_identity != pin.incarnation.kernel_object {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB bus entry was replaced during evidence collection",
            ));
        }
        Ok(())
    }
}

fn verify_usb_membership(
    directory: RawFd,
    object_relative: &Path,
    roots: &CheckedRoots,
) -> Result<(), UsbError> {
    let target = readlinkat(directory, "subsystem")
        .map_err(|error| io_unavailable("cannot inspect USB subsystem membership", error))?;
    let relative = resolve_link(&roots.sys_path, object_relative, &target)
        .ok_or_else(|| unavailable("USB subsystem link escapes checked sysfs"))?;
    if relative != Path::new("bus/usb") {
        return Err(unavailable("object is not a member of the USB subsystem"));
    }
    Ok(())
}

fn read_incarnation(
    directory: RawFd,
    busid: &BusId,
    relative: &Path,
    boot: &BootIdentityValue,
    roots: &CheckedRoots,
) -> Result<DeviceIncarnation, UsbError> {
    if !matches!(boot, BootIdentityValue::Known(_)) {
        return Err(unavailable(
            "privileged USB evidence requires a known boot identity",
        ));
    }
    let busnum = parse_decimal_u16(&read_attribute(
        directory,
        c"busnum",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let devnum = parse_decimal_u16(&read_attribute(
        directory,
        c"devnum",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    if !(1..=255).contains(&busnum) || !(1..=127).contains(&devnum) {
        return Err(unavailable(
            "USB bus/device number is outside the supported layout",
        ));
    }
    let serial = read_optional_attribute(directory, c"serial", roots, 256)?;
    Ok(DeviceIncarnation {
        boot: boot.clone(),
        topology_path: relative
            .strip_prefix("devices")
            .map_err(|_| unavailable("USB topology is outside the devices tree"))?
            .to_string_lossy()
            .into_owned(),
        busid: busid.clone(),
        busnum,
        devnum,
        id: UsbId {
            vendor: parse_fixed_hex_u16(&read_attribute(
                directory,
                c"idVendor",
                roots,
                ATTRIBUTE_LIMIT,
            )?)?,
            product: parse_fixed_hex_u16(&read_attribute(
                directory,
                c"idProduct",
                roots,
                ATTRIBUTE_LIMIT,
            )?)?,
        },
        serial,
        serial_truncated: false,
        descriptors: DescriptorEvidence {
            bcd_device: parse_fixed_hex_u16(&read_attribute(
                directory,
                c"bcdDevice",
                roots,
                ATTRIBUTE_LIMIT,
            )?)?,
            device_class: parse_fixed_hex_u8(&read_attribute(
                directory,
                c"bDeviceClass",
                roots,
                ATTRIBUTE_LIMIT,
            )?)?,
            configuration_count: parse_decimal_u8(
                &read_attribute(directory, c"bNumConfigurations", roots, ATTRIBUTE_LIMIT)?,
                true,
            )?,
        },
        kernel_object: identity(directory)?,
    })
}

fn read_snapshot_from_pin(
    roots: &CheckedRoots,
    pin: &PinnedDevice,
) -> Result<RootSnapshot, UsbError> {
    let directory = pin.directory.as_raw_fd();
    check_root_incarnation(directory, roots, &pin.incarnation)?;
    let configuration_value = parse_decimal_u8(
        &read_attribute(directory, c"bConfigurationValue", roots, ATTRIBUTE_LIMIT)?,
        true,
    )?;
    let interface_count = parse_decimal_u8(
        &read_attribute(directory, c"bNumInterfaces", roots, ATTRIBUTE_LIMIT)?,
        true,
    )?;
    if usize::from(interface_count) > MAX_INTERFACES_PER_DEVICE {
        return Err(unavailable(
            "USB interface count exceeds the supported bound",
        ));
    }
    let device_subclass = parse_fixed_hex_u8(&read_attribute(
        directory,
        c"bDeviceSubClass",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let device_protocol = parse_fixed_hex_u8(&read_attribute(
        directory,
        c"bDeviceProtocol",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let configuration_count = parse_decimal_u8(
        &read_attribute(directory, c"bNumConfigurations", roots, ATTRIBUTE_LIMIT)?,
        true,
    )?;
    let speed = parse_speed(&read_attribute(
        directory,
        c"speed",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let descriptor_bytes = read_attribute(directory, c"descriptors", roots, DESCRIPTOR_LIMIT)?;
    let parsed = parse_descriptors(
        &descriptor_bytes,
        configuration_value,
        &pin.incarnation,
        device_subclass,
        device_protocol,
        speed,
    )?;
    if parsed.interface_numbers.len() != usize::from(interface_count) {
        return Err(unavailable(
            "descriptor and sysfs interface counts disagree",
        ));
    }

    let mut bindings = Vec::new();
    let mut targets = Vec::new();
    let device_driver = read_driver_target(directory, &pin.relative, roots, &mut targets)?;
    let mut current_facts = Vec::new();
    let mut current_numbers = BTreeSet::new();
    for name in directory_names(directory, DIRECTORY_ENTRY_LIMIT)? {
        let Some(name) = name.to_str() else {
            return Err(unavailable("USB object name is not valid UTF-8"));
        };
        let Some((named_configuration, named_number)) =
            parse_interface_name(name, &pin.incarnation.busid)?
        else {
            continue;
        };
        if named_configuration != configuration_value {
            return Err(unavailable(
                "USB interface name has the wrong configuration",
            ));
        }
        if current_facts.len() >= MAX_INTERFACES_PER_DEVICE || !current_numbers.insert(named_number)
        {
            return Err(unavailable(
                "USB current interface number is duplicated or oversized",
            ));
        }
        let interface = open_component_dir(
            directory,
            name,
            roots.expected_uid,
            roots.expected_filesystem_type,
        )?;
        let relative = pin.relative.join(name);
        verify_usb_membership(interface.as_raw_fd(), &relative, roots)?;
        let bus_target = readlinkat(roots.bus_devices.as_raw_fd(), name)
            .map_err(|error| io_unavailable("cannot verify USB interface bus membership", error))?;
        let bus_relative = resolve_link(&roots.sys_path, Path::new("bus/usb/devices"), &bus_target)
            .ok_or_else(|| unavailable("USB interface bus link escapes checked sysfs"))?;
        if bus_relative != relative {
            return Err(unavailable("USB interface bus membership is inconsistent"));
        }
        let number = parse_fixed_hex_u8(&read_attribute(
            interface.as_raw_fd(),
            c"bInterfaceNumber",
            roots,
            ATTRIBUTE_LIMIT,
        )?)?;
        let class = parse_fixed_hex_u8(&read_attribute(
            interface.as_raw_fd(),
            c"bInterfaceClass",
            roots,
            ATTRIBUTE_LIMIT,
        )?)?;
        let subclass = parse_fixed_hex_u8(&read_attribute(
            interface.as_raw_fd(),
            c"bInterfaceSubClass",
            roots,
            ATTRIBUTE_LIMIT,
        )?)?;
        let protocol = parse_fixed_hex_u8(&read_attribute(
            interface.as_raw_fd(),
            c"bInterfaceProtocol",
            roots,
            ATTRIBUTE_LIMIT,
        )?)?;
        let alternate = parse_decimal_u8(
            &read_attribute(
                interface.as_raw_fd(),
                c"bAlternateSetting",
                roots,
                ATTRIBUTE_LIMIT,
            )?,
            false,
        )?;
        if number != named_number {
            return Err(unavailable(
                "USB interface name and descriptor number disagree",
            ));
        }
        let driver = read_driver_target(interface.as_raw_fd(), &relative, roots, &mut targets)?;
        bindings.push(InterfaceDriver {
            interface: name.to_owned(),
            class: Some(class),
            driver: driver.clone(),
        });
        current_facts.push((
            name.to_owned(),
            number,
            class,
            subclass,
            protocol,
            alternate,
            driver,
        ));
    }
    current_facts.sort_by(|left, right| left.0.cmp(&right.0));
    bindings.sort_by(|left, right| left.interface.cmp(&right.interface));
    if current_facts.len() != usize::from(interface_count)
        || current_numbers != parsed.interface_numbers
    {
        return Err(unavailable("actual USB interface set is not exact"));
    }

    let mut interfaces = parsed.interfaces;
    for fact in &current_facts {
        let matching = interfaces
            .iter_mut()
            .find(|descriptor| {
                descriptor.number == fact.1 && descriptor.alternate_setting == fact.5
            })
            .ok_or_else(|| unavailable("current interface is absent from descriptors"))?;
        if matching.class != fact.2 || matching.subclass != fact.3 || matching.protocol != fact.4 {
            return Err(unavailable(
                "sysfs and binary interface descriptors disagree",
            ));
        }
        matching.name.clone_from(&fact.0);
        matching.driver.clone_from(&fact.6);
    }
    if current_numbers.iter().any(|number| {
        interfaces
            .iter()
            .filter(|descriptor| descriptor.number == *number && !descriptor.name.is_empty())
            .count()
            != 1
    }) {
        return Err(unavailable(
            "current USB interface descriptor is not unique",
        ));
    }
    interfaces.sort_by_key(|value| (value.number, value.alternate_setting));
    let mut configurations = parsed.configurations;
    let active = configurations
        .iter_mut()
        .find(|configuration| configuration.value == configuration_value)
        .ok_or_else(|| unavailable("active USB configuration is absent"))?;
    active.interfaces.clone_from(&interfaces);
    targets.sort_by(|left, right| {
        left.driver
            .cmp(&right.driver)
            .then_with(|| left.object.device.cmp(&right.object.device))
            .then_with(|| left.object.inode.cmp(&right.object.inode))
    });
    targets.dedup();

    let mut descendants = Vec::new();
    collect_descendants(directory, &pin.relative, roots, &mut descendants)?;
    let driver_links: std::collections::BTreeMap<_, _> = descendants
        .iter()
        .filter(|entry| {
            entry.kind == DescendantKind::MembershipLink
                && entry.relationship_kind == DescendantRelationship::Driver
        })
        .filter_map(|entry| {
            let parent = Path::new(&entry.origin)
                .parent()?
                .to_string_lossy()
                .into_owned();
            let driver = Path::new(&entry.relationship)
                .file_name()?
                .to_str()?
                .to_owned();
            Some((parent, driver))
        })
        .collect();
    for entry in &mut descendants {
        if entry.kind != DescendantKind::MembershipLink {
            entry.driver = driver_links.get(&entry.origin).cloned();
        }
    }
    descendants.sort_by(|left, right| left.origin.cmp(&right.origin));
    if descendants
        .windows(2)
        .any(|pair| pair[0].origin == pair[1].origin)
    {
        return Err(unavailable("USB descendant census is duplicated"));
    }

    Ok(RootSnapshot {
        incarnation: pin.incarnation.clone(),
        drivers: DriverSnapshot {
            busid: Some(pin.incarnation.busid.clone()),
            device_driver,
            interfaces: bindings,
        },
        configuration_value,
        interface_count,
        device_subclass,
        device_protocol,
        configuration_count,
        speed,
        descriptors: descriptor_bytes,
        configurations,
        interfaces,
        saved_driver_targets: targets,
        declared_descendant_count: u16::try_from(descendants.len())
            .map_err(|_| unavailable("USB descendant count exceeds its bound"))?,
        descendant_objects: descendants,
    })
}

fn check_root_incarnation(
    directory: RawFd,
    roots: &CheckedRoots,
    incarnation: &DeviceIncarnation,
) -> Result<(), UsbError> {
    if !matches!(incarnation.boot, crate::BootIdentityValue::Known(_)) {
        return Err(unavailable(
            "privileged USB evidence requires a known boot identity",
        ));
    }
    let vendor = parse_fixed_hex_u16(&read_attribute(
        directory,
        c"idVendor",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let product = parse_fixed_hex_u16(&read_attribute(
        directory,
        c"idProduct",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let bcd_device = parse_fixed_hex_u16(&read_attribute(
        directory,
        c"bcdDevice",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let device_class = parse_fixed_hex_u8(&read_attribute(
        directory,
        c"bDeviceClass",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let configuration_count = parse_decimal_u8(
        &read_attribute(directory, c"bNumConfigurations", roots, ATTRIBUTE_LIMIT)?,
        true,
    )?;
    let busnum = parse_decimal_u16(&read_attribute(
        directory,
        c"busnum",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    let devnum = parse_decimal_u16(&read_attribute(
        directory,
        c"devnum",
        roots,
        ATTRIBUTE_LIMIT,
    )?)?;
    if !(1..=255).contains(&busnum) || !(1..=127).contains(&devnum) {
        return Err(unavailable(
            "USB bus/device number is outside the supported layout",
        ));
    }
    let serial = read_optional_attribute(directory, c"serial", roots, 256)?;
    if serial.as_ref().is_some_and(|bytes| bytes.len() > 256)
        || incarnation.serial_truncated
        || incarnation.id.vendor != vendor
        || incarnation.id.product != product
        || incarnation.busnum != busnum
        || incarnation.devnum != devnum
        || incarnation.descriptors.bcd_device != bcd_device
        || incarnation.descriptors.device_class != device_class
        || incarnation.descriptors.configuration_count != configuration_count
        || incarnation.serial != serial
    {
        return Err(UsbError::new(
            UsbErrorKind::IncarnationChanged,
            "privileged USB identity differs from the pinned incarnation",
        ));
    }
    Ok(())
}

struct ParsedDescriptors {
    configurations: Vec<ConfigurationEvidence>,
    interfaces: Vec<RootInterfaceDescriptor>,
    interface_numbers: BTreeSet<u8>,
}

fn parse_descriptors(
    bytes: &[u8],
    active_configuration: u8,
    incarnation: &DeviceIncarnation,
    device_subclass: u8,
    device_protocol: u8,
    speed: UsbSpeed,
) -> Result<ParsedDescriptors, UsbError> {
    if bytes.is_empty() || bytes.len() > DESCRIPTOR_LIMIT {
        return Err(unavailable("USB descriptors are missing or oversized"));
    }
    let mut offset = 0_usize;
    let mut saw_device = false;
    let mut configuration_end = None::<usize>;
    let mut current_configuration = None::<usize>;
    let mut current_interface = None::<usize>;
    let mut pending_endpoint = None::<(usize, usize)>;
    let mut configurations = Vec::<ConfigurationEvidence>::new();
    let mut configuration_values = BTreeSet::new();

    while offset < bytes.len() {
        let length = usize::from(bytes[offset]);
        if length < 2
            || offset
                .checked_add(length)
                .is_none_or(|end| end > bytes.len())
        {
            return Err(unavailable("USB descriptor length is invalid"));
        }
        if configuration_end.is_some_and(|end| offset == end) {
            if matches!(speed, UsbSpeed::Super | UsbSpeed::SuperPlus) && pending_endpoint.is_some()
            {
                return Err(unavailable("SuperSpeed endpoint lacks its companion"));
            }
            configuration_end = None;
            current_configuration = None;
            current_interface = None;
            pending_endpoint = None;
        }
        let descriptor = &bytes[offset..offset + length];
        let descriptor_type = descriptor[1];
        if pending_endpoint.is_some() && descriptor_type != 0x30 {
            if matches!(speed, UsbSpeed::Super | UsbSpeed::SuperPlus) {
                return Err(unavailable(
                    "SuperSpeed endpoint lacks its ordered companion",
                ));
            }
            pending_endpoint = None;
        }
        match descriptor_type {
            1 => {
                if length != 18 || saw_device || offset != 0 || current_configuration.is_some() {
                    return Err(unavailable(
                        "USB device descriptor is missing or duplicated",
                    ));
                }
                saw_device = true;
                let le16 = |low: u8, high: u8| u16::from_le_bytes([low, high]);
                if le16(descriptor[8], descriptor[9]) != incarnation.id.vendor
                    || le16(descriptor[10], descriptor[11]) != incarnation.id.product
                    || le16(descriptor[12], descriptor[13]) != incarnation.descriptors.bcd_device
                    || descriptor[4] != incarnation.descriptors.device_class
                    || descriptor[5] != device_subclass
                    || descriptor[6] != device_protocol
                    || descriptor[17] != incarnation.descriptors.configuration_count
                {
                    return Err(unavailable(
                        "USB device descriptor conflicts with sysfs identity",
                    ));
                }
            }
            2 => {
                if length != 9 || !saw_device || configuration_end.is_some() {
                    return Err(unavailable("USB configuration descriptor is truncated"));
                }
                let total = u16::from_le_bytes([descriptor[2], descriptor[3]]);
                let total_usize = usize::from(total);
                if total_usize < length
                    || offset
                        .checked_add(total_usize)
                        .is_none_or(|end| end > bytes.len())
                    || descriptor[5] == 0
                    || !configuration_values.insert(descriptor[5])
                {
                    return Err(unavailable("USB configuration framing is invalid"));
                }
                configurations.push(ConfigurationEvidence {
                    value: descriptor[5],
                    declared_interface_count: descriptor[4],
                    total_length: total,
                    interfaces: Vec::new(),
                    iads: Vec::new(),
                    opaque_descriptors: Vec::new(),
                });
                current_configuration = Some(configurations.len() - 1);
                configuration_end = Some(offset + total_usize);
                current_interface = None;
            }
            11 => {
                let config_index = current_configuration
                    .ok_or_else(|| unavailable("IAD descriptor is outside a configuration"))?;
                if length != 8 || descriptor[3] == 0 {
                    return Err(unavailable("USB IAD descriptor is invalid"));
                }
                let iad = IadEvidence {
                    first_interface: descriptor[2],
                    interface_count: descriptor[3],
                    function_class: descriptor[4],
                    function_subclass: descriptor[5],
                    function_protocol: descriptor[6],
                };
                let end = iad
                    .first_interface
                    .checked_add(iad.interface_count)
                    .ok_or_else(|| unavailable("USB IAD range overflows"))?;
                let configuration = &configurations[config_index];
                if configuration.interfaces.iter().any(|interface| {
                    interface.number >= iad.first_interface && interface.number < end
                }) || configuration.iads.iter().any(|prior| {
                    let prior_end = prior.first_interface + prior.interface_count;
                    iad.first_interface < prior_end && prior.first_interface < end
                }) {
                    return Err(unavailable("USB IAD is late or overlaps another range"));
                }
                configurations[config_index].iads.push(iad);
                current_interface = None;
            }
            4 => {
                let config_index = current_configuration.ok_or_else(|| {
                    unavailable("interface descriptor is outside a configuration")
                })?;
                if length != 9 {
                    return Err(unavailable(
                        "USB interface descriptor has an invalid length",
                    ));
                }
                let configuration_value = configurations[config_index].value;
                let number = descriptor[2];
                let alternate = descriptor[3];
                if configurations[config_index]
                    .interfaces
                    .iter()
                    .any(|value| value.number == number && value.alternate_setting == alternate)
                {
                    return Err(unavailable("USB interface descriptor is duplicated"));
                }
                configurations[config_index]
                    .interfaces
                    .push(RootInterfaceDescriptor {
                        name: String::new(),
                        configuration_value,
                        number,
                        class: descriptor[5],
                        subclass: descriptor[6],
                        protocol: descriptor[7],
                        alternate_setting: alternate,
                        declared_endpoint_count: descriptor[4],
                        endpoints: Vec::with_capacity(usize::from(descriptor[4])),
                        declared_cdc_descriptor_count: 0,
                        cdc_union: None,
                        iad: None,
                        opaque_descriptors: Vec::new(),
                        driver: None,
                    });
                current_interface = Some(configurations[config_index].interfaces.len() - 1);
            }
            5 => {
                let config_index = current_configuration
                    .ok_or_else(|| unavailable("endpoint is outside a configuration"))?;
                let interface_index = current_interface
                    .ok_or_else(|| unavailable("endpoint precedes its interface"))?;
                let interface_class =
                    configurations[config_index].interfaces[interface_index].class;
                if length != 7 && !(length == 9 && interface_class == 0x01) {
                    return Err(unavailable("USB endpoint descriptor has an invalid length"));
                }
                let address = descriptor[2];
                let attributes = descriptor[3];
                let transfer_type = attributes & 0x03;
                let max_packet_size = u16::from_le_bytes([descriptor[4], descriptor[5]]);
                let packet_size = max_packet_size & 0x07ff;
                let multiplier = (max_packet_size >> 11) & 0x03;
                let interface = &configurations[config_index].interfaces[interface_index];
                if address & 0x0f == 0
                    || address & 0x70 != 0
                    || packet_size == 0
                    || (matches!(speed, UsbSpeed::High)
                        && matches!(transfer_type, 1 | 3)
                        && multiplier == 3)
                    || interface
                        .endpoints
                        .iter()
                        .any(|value| value.address == address)
                {
                    return Err(unavailable("USB endpoint layout is invalid or duplicated"));
                }
                configurations[config_index].interfaces[interface_index]
                    .endpoints
                    .push(EndpointEvidence {
                        address,
                        attributes,
                        max_packet_size,
                        interval: descriptor[6],
                        descriptor_length: length as u8,
                        audio_extension: descriptor[7..].to_vec(),
                        companion: None,
                        deviations: Vec::new(),
                    });
                let endpoint_index = configurations[config_index].interfaces[interface_index]
                    .endpoints
                    .len()
                    - 1;
                pending_endpoint = Some((interface_index, endpoint_index));
            }
            0x30 => {
                let config_index = current_configuration
                    .ok_or_else(|| unavailable("endpoint companion is outside a configuration"))?;
                let (interface_index, endpoint_index) = pending_endpoint
                    .take()
                    .ok_or_else(|| unavailable("endpoint companion lacks an ordered endpoint"))?;
                if length != 6 || !matches!(speed, UsbSpeed::Super | UsbSpeed::SuperPlus) {
                    return Err(unavailable("USB endpoint companion layout is invalid"));
                }
                let endpoint = &mut configurations[config_index].interfaces[interface_index]
                    .endpoints[endpoint_index];
                endpoint.companion = Some(EndpointCompanionEvidence {
                    max_burst: descriptor[2],
                    attributes: descriptor[3],
                    bytes_per_interval: u16::from_le_bytes([descriptor[4], descriptor[5]]),
                });
            }
            0x24 | 0x25 => {
                let config_index = current_configuration
                    .ok_or_else(|| unavailable("class descriptor is outside a configuration"))?;
                let interface_index = current_interface
                    .ok_or_else(|| unavailable("class descriptor precedes its interface"))?;
                let is_cdc = descriptor_type == 0x24
                    && configurations[config_index].interfaces[interface_index].class == 0x02;
                if !is_cdc {
                    let interface = &mut configurations[config_index].interfaces[interface_index];
                    interface.opaque_descriptors.push(OpaqueDescriptorEvidence {
                        descriptor_type,
                        length: length as u8,
                        position: u16::try_from(offset)
                            .map_err(|_| unavailable("descriptor position is out of range"))?,
                        owning_interface: Some((interface.number, interface.alternate_setting)),
                        bytes: descriptor.to_vec(),
                    });
                    pending_endpoint = None;
                    if configuration_end.is_some_and(|end| offset + length > end) {
                        return Err(unavailable(
                            "descriptor crosses USB configuration wTotalLength",
                        ));
                    }
                    offset += length;
                    continue;
                }
                if length < 3 {
                    return Err(unavailable("CDC descriptor is truncated"));
                }
                let subtype = descriptor[2];
                let interface_number =
                    configurations[config_index].interfaces[interface_index].number;
                let interface = &mut configurations[config_index].interfaces[interface_index];
                match subtype {
                    0x00 if length == 5 => {
                        let association =
                            interface.cdc_union.get_or_insert(CdcAssociationEvidence {
                                header_bcd_cdc: None,
                                master_interface: interface_number,
                                slave_interfaces: Vec::new(),
                                call_management: None,
                                acm_capabilities: None,
                                ethernet: None,
                            });
                        if association
                            .header_bcd_cdc
                            .replace(u16::from_le_bytes([descriptor[3], descriptor[4]]))
                            .is_some()
                        {
                            return Err(unavailable("CDC Header descriptor is duplicated"));
                        }
                    }
                    0x01 if length == 5 => {
                        let association =
                            interface.cdc_union.get_or_insert(CdcAssociationEvidence {
                                header_bcd_cdc: None,
                                master_interface: interface_number,
                                slave_interfaces: Vec::new(),
                                call_management: None,
                                acm_capabilities: None,
                                ethernet: None,
                            });
                        if association
                            .call_management
                            .replace((descriptor[3], descriptor[4]))
                            .is_some()
                        {
                            return Err(unavailable(
                                "CDC Call Management descriptor is duplicated",
                            ));
                        }
                    }
                    0x02 if length == 4 => {
                        let association =
                            interface.cdc_union.get_or_insert(CdcAssociationEvidence {
                                header_bcd_cdc: None,
                                master_interface: interface_number,
                                slave_interfaces: Vec::new(),
                                call_management: None,
                                acm_capabilities: None,
                                ethernet: None,
                            });
                        if association
                            .acm_capabilities
                            .replace(descriptor[3])
                            .is_some()
                        {
                            return Err(unavailable("CDC ACM descriptor is duplicated"));
                        }
                    }
                    0x06 if length >= 5 => {
                        let association =
                            interface.cdc_union.get_or_insert(CdcAssociationEvidence {
                                header_bcd_cdc: None,
                                master_interface: interface_number,
                                slave_interfaces: Vec::new(),
                                call_management: None,
                                acm_capabilities: None,
                                ethernet: None,
                            });
                        if !association.slave_interfaces.is_empty()
                            || association.master_interface != interface_number
                        {
                            return Err(unavailable("CDC Union descriptor is duplicated"));
                        }
                        association.master_interface = descriptor[3];
                        association.slave_interfaces = descriptor[4..].to_vec();
                    }
                    0x0f if length == 13 => {
                        let association =
                            interface.cdc_union.get_or_insert(CdcAssociationEvidence {
                                header_bcd_cdc: None,
                                master_interface: interface_number,
                                slave_interfaces: Vec::new(),
                                call_management: None,
                                acm_capabilities: None,
                                ethernet: None,
                            });
                        if association
                            .ethernet
                            .replace(CdcEthernetEvidence {
                                mac_string_index: descriptor[3],
                                statistics: u32::from_le_bytes([
                                    descriptor[4],
                                    descriptor[5],
                                    descriptor[6],
                                    descriptor[7],
                                ]),
                                max_segment_size: u16::from_le_bytes([
                                    descriptor[8],
                                    descriptor[9],
                                ]),
                                multicast_filters: u16::from_le_bytes([
                                    descriptor[10],
                                    descriptor[11],
                                ]),
                                power_filters: descriptor[12],
                            })
                            .is_some()
                        {
                            return Err(unavailable("CDC Ethernet descriptor is duplicated"));
                        }
                    }
                    0x00 | 0x01 | 0x02 | 0x06 | 0x0f => {
                        return Err(unavailable(
                            "supported CDC descriptor has an invalid length",
                        ));
                    }
                    _ => interface.opaque_descriptors.push(OpaqueDescriptorEvidence {
                        descriptor_type,
                        length: length as u8,
                        position: u16::try_from(offset)
                            .map_err(|_| unavailable("descriptor position is out of range"))?,
                        owning_interface: Some((interface.number, interface.alternate_setting)),
                        bytes: descriptor.to_vec(),
                    }),
                }
                interface.declared_cdc_descriptor_count = interface
                    .declared_cdc_descriptor_count
                    .checked_add(1)
                    .ok_or_else(|| unavailable("too many CDC descriptors"))?;
            }
            _ => {
                let config_index = current_configuration
                    .ok_or_else(|| unavailable("descriptor is outside a configuration"))?;
                let opaque = OpaqueDescriptorEvidence {
                    descriptor_type,
                    length: length as u8,
                    position: u16::try_from(offset)
                        .map_err(|_| unavailable("descriptor position is out of range"))?,
                    owning_interface: current_interface.map(|interface_index| {
                        let interface = &configurations[config_index].interfaces[interface_index];
                        (interface.number, interface.alternate_setting)
                    }),
                    bytes: descriptor.to_vec(),
                };
                if let Some(interface_index) = current_interface {
                    configurations[config_index].interfaces[interface_index]
                        .opaque_descriptors
                        .push(opaque);
                } else {
                    configurations[config_index].opaque_descriptors.push(opaque);
                }
            }
        }
        if configuration_end.is_some_and(|end| offset + length > end) {
            return Err(unavailable(
                "descriptor crosses USB configuration wTotalLength",
            ));
        }
        offset += length;
    }
    if configuration_end.is_some_and(|end| end != bytes.len())
        || !saw_device
        || configurations.len() != usize::from(incarnation.descriptors.configuration_count)
    {
        return Err(unavailable(
            "USB descriptor configuration framing is incomplete",
        ));
    }
    if matches!(speed, UsbSpeed::Super | UsbSpeed::SuperPlus) && pending_endpoint.is_some() {
        return Err(unavailable("SuperSpeed endpoint lacks its companion"));
    }

    for configuration in &mut configurations {
        let numbers: BTreeSet<_> = configuration
            .interfaces
            .iter()
            .map(|value| value.number)
            .collect();
        if numbers.len() != usize::from(configuration.declared_interface_count)
            || numbers.len() > MAX_INTERFACES_PER_DEVICE
            || configuration.interfaces.is_empty()
            || configuration.interfaces.len() > MAX_INTERFACES_PER_DEVICE * 16
            || configuration.interfaces.iter().any(|interface| {
                interface.endpoints.len() != usize::from(interface.declared_endpoint_count)
            })
        {
            return Err(unavailable("USB configuration members are incomplete"));
        }
        for iad in &configuration.iads {
            let end = iad.first_interface + iad.interface_count;
            if (iad.first_interface..end).any(|number| !numbers.contains(&number)) {
                return Err(unavailable("USB IAD names an absent interface"));
            }
        }
        for interface in &mut configuration.interfaces {
            for endpoint in &mut interface.endpoints {
                let deviations = endpoint_deviations(speed, endpoint)?;
                endpoint.deviations = deviations;
            }
        }
        for interface in &mut configuration.interfaces {
            interface.iad = configuration.iads.iter().copied().find(|iad| {
                interface.number >= iad.first_interface
                    && interface.number < iad.first_interface + iad.interface_count
            });
            if let Some(cdc) = &interface.cdc_union {
                let mut slaves = BTreeSet::new();
                if (!cdc.slave_interfaces.is_empty()
                    && (cdc.master_interface != interface.number
                        || cdc.slave_interfaces.iter().any(|number| {
                            *number == cdc.master_interface
                                || !numbers.contains(number)
                                || !slaves.insert(*number)
                        })))
                    || cdc
                        .call_management
                        .is_some_and(|(_, data)| !numbers.contains(&data))
                {
                    return Err(unavailable(
                        "CDC association conflicts with its configuration",
                    ));
                }
            }
        }
        configuration
            .interfaces
            .sort_by_key(|value| (value.number, value.alternate_setting));
    }
    configurations.sort_by_key(|value| value.value);
    let active = configurations
        .iter()
        .find(|configuration| configuration.value == active_configuration)
        .ok_or_else(|| unavailable("active USB configuration is absent"))?;
    Ok(ParsedDescriptors {
        interfaces: active.interfaces.clone(),
        interface_numbers: active.interfaces.iter().map(|value| value.number).collect(),
        configurations,
    })
}

pub(crate) fn parse_interface_name(
    name: &str,
    busid: &BusId,
) -> Result<Option<(u8, u8)>, UsbError> {
    let Some(suffix) = name.strip_prefix(busid.as_str()) else {
        return Ok(None);
    };
    let Some(suffix) = suffix.strip_prefix(':') else {
        return Ok(None);
    };
    let (configuration, number) = suffix
        .split_once('.')
        .ok_or_else(|| unavailable("USB interface name is malformed"))?;
    if configuration.is_empty()
        || number.is_empty()
        || configuration.bytes().any(|byte| !byte.is_ascii_digit())
        || number.bytes().any(|byte| !byte.is_ascii_digit())
        || number.contains('.')
    {
        return Err(unavailable("USB interface name is malformed"));
    }
    let configuration = configuration
        .parse::<u8>()
        .map_err(|_| unavailable("USB interface configuration is out of range"))?;
    let number = number
        .parse::<u8>()
        .map_err(|_| unavailable("USB interface number is out of range"))?;
    Ok(Some((configuration, number)))
}

fn read_driver_target(
    directory: RawFd,
    object_relative: &Path,
    roots: &CheckedRoots,
    targets: &mut Vec<SavedDriverTarget>,
) -> Result<Option<String>, UsbError> {
    let target = match readlinkat(directory, "driver") {
        Ok(target) => target,
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(error) => return Err(io_unavailable("cannot inspect USB driver link", error)),
    };
    let relative = resolve_link(&roots.sys_path, object_relative, &target)
        .ok_or_else(|| unavailable("USB driver link escapes the checked sysfs root"))?;
    let name_path = relative
        .strip_prefix("bus/usb/drivers")
        .map_err(|_| unavailable("USB driver link escapes the USB driver tree"))?;
    if name_path.components().count() != 1 {
        return Err(unavailable("USB driver name is not one component"));
    }
    let name = name_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| unavailable("USB driver name is invalid"))?;
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(unavailable("USB driver name is invalid"));
    }
    let driver = open_component_dir(
        roots.drivers.as_raw_fd(),
        name,
        roots.expected_uid,
        roots.expected_filesystem_type,
    )?;
    targets.push(SavedDriverTarget {
        driver: name.to_owned(),
        object: identity(driver.as_raw_fd())?,
    });
    Ok(Some(name.to_owned()))
}

fn collect_descendants(
    directory: RawFd,
    relative: &Path,
    roots: &CheckedRoots,
    result: &mut Vec<DescendantEvidence>,
) -> Result<(), UsbError> {
    for name in directory_names(directory, DIRECTORY_ENTRY_LIMIT)? {
        let name_c = CString::new(name.as_bytes())
            .map_err(|_| unavailable("USB descendant name contains NUL"))?;
        let stat = statat(directory, &name_c)?;
        match stat.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {
                if stat.st_uid != roots.expected_uid || stat.st_mode & 0o022 != 0 {
                    return Err(unavailable("USB descendant directory has unsafe metadata"));
                }
                if result.len() >= DESCENDANT_LIMIT {
                    return Err(unavailable(
                        "USB descendant set exceeds the supported bound",
                    ));
                }
                #[cfg(test)]
                if let Some(hook) = &roots.hook {
                    hook(FixtureHookPoint::DescendantOpen, &name_c, None);
                }
                let child = open_component_dir_os(
                    directory,
                    &name,
                    roots.expected_uid,
                    roots.expected_filesystem_type,
                )?;
                let opened = fstat(child.as_raw_fd())?;
                if opened.st_dev != stat.st_dev || opened.st_ino != stat.st_ino {
                    return Err(unavailable("USB descendant changed between stat and open"));
                }
                let child_relative = relative.join(&name);
                let rdev = match read_optional_attribute(child.as_raw_fd(), c"dev", roots, 32)? {
                    Some(bytes) => Some(parse_device_number(&bytes)?),
                    None => None,
                };
                let (subsystem, subsystem_target) = verified_membership_target(
                    child.as_raw_fd(),
                    &child_relative,
                    "subsystem",
                    roots,
                )?;
                let subsystem_name = subsystem
                    .file_name()
                    .and_then(|value| value.to_str())
                    .ok_or_else(|| unavailable("descendant subsystem name is invalid"))?;
                let kind = match (rdev.is_some(), subsystem_name) {
                    (true, "block") => DescendantKind::BlockNode,
                    (true, "tty" | "input" | "hidraw") => DescendantKind::CharacterNode,
                    (true, _) => {
                        return Err(unavailable("node descendant subsystem is unrecognized"))
                    }
                    (false, "usb" | "usb-serial" | "net") => DescendantKind::SysfsObject,
                    (false, "tty" | "block" | "input" | "hidraw") => {
                        return Err(unavailable("node-role descendant lacks a device number"))
                    }
                    (false, _) => {
                        return Err(unavailable("non-node descendant subsystem is unrecognized"))
                    }
                };
                result.push(DescendantEvidence {
                    object: KernelObjectIdentity {
                        device: opened.st_dev,
                        inode: opened.st_ino,
                    },
                    kind,
                    rdev,
                    origin: child_relative.to_string_lossy().into_owned(),
                    relationship_kind: DescendantRelationship::Subsystem,
                    relationship: subsystem.to_string_lossy().into_owned(),
                    driver: None,
                    target: Some(subsystem_target),
                });
                collect_descendants(child.as_raw_fd(), &child_relative, roots, result)?;
            }
            libc::S_IFLNK => {
                let Some(link_name) = name.to_str() else {
                    return Err(unavailable("USB descendant link name is invalid"));
                };
                if !matches!(link_name, "driver" | "subsystem") {
                    return Err(unavailable(
                        "USB descendant has an unrecognized membership link",
                    ));
                }
                let (resolved, target_identity) =
                    verified_membership_target(directory, relative, link_name, roots)?;
                if link_name == "subsystem" && !recognized_subsystem_path(&resolved) {
                    return Err(unavailable(
                        "descendant subsystem membership is inconsistent",
                    ));
                }
                if link_name == "driver" && !recognized_driver_path(&resolved) {
                    return Err(unavailable("descendant driver membership is inconsistent"));
                }
                if result.len() >= DESCENDANT_LIMIT {
                    return Err(unavailable(
                        "USB descendant set exceeds the supported bound",
                    ));
                }
                result.push(DescendantEvidence {
                    object: KernelObjectIdentity {
                        device: stat.st_dev,
                        inode: stat.st_ino,
                    },
                    kind: DescendantKind::MembershipLink,
                    rdev: None,
                    origin: relative.join(&name).to_string_lossy().into_owned(),
                    relationship_kind: if link_name == "driver" {
                        DescendantRelationship::Driver
                    } else {
                        DescendantRelationship::Subsystem
                    },
                    relationship: resolved.to_string_lossy().into_owned(),
                    driver: None,
                    target: Some(target_identity),
                });
            }
            libc::S_IFREG => {}
            _ => return Err(unavailable("USB descendant has an unsupported object type")),
        }
    }
    Ok(())
}

fn canonical_relative_path(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    !text.is_empty()
        && !text.starts_with('/')
        && !text
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn recognized_subsystem_name(name: &str) -> bool {
    matches!(
        name,
        "usb" | "usb-serial" | "tty" | "block" | "input" | "hidraw" | "net"
    )
}

fn recognized_subsystem_path(path: &Path) -> bool {
    let mut components = path.components();
    matches!(components.next(), Some(Component::Normal(value)) if value == "bus")
        && matches!(components.next(), Some(Component::Normal(value)) if value.to_str().is_some_and(recognized_subsystem_name))
        && components.next().is_none()
}

fn recognized_driver_path(path: &Path) -> bool {
    let mut components = path.components();
    matches!(components.next(), Some(Component::Normal(value)) if value == "bus")
        && matches!(components.next(), Some(Component::Normal(value)) if value.to_str().is_some_and(recognized_subsystem_name))
        && matches!(components.next(), Some(Component::Normal(value)) if value == "drivers")
        && matches!(components.next(), Some(Component::Normal(value)) if value.to_str().is_some_and(valid_driver_name))
        && components.next().is_none()
}

fn verified_membership_target(
    directory: RawFd,
    relative: &Path,
    link_name: &str,
    roots: &CheckedRoots,
) -> Result<(PathBuf, KernelObjectIdentity), UsbError> {
    let target = readlinkat(directory, link_name)
        .map_err(|error| io_unavailable("cannot inspect descendant membership link", error))?;
    let resolved = resolve_link(&roots.sys_path, relative, &target)
        .ok_or_else(|| unavailable("descendant membership link escapes checked sysfs"))?;
    let opened = open_relative_dir(
        roots.sys.as_raw_fd(),
        &resolved,
        roots.expected_uid,
        roots.expected_filesystem_type,
    )
    .map_err(|_| unavailable("descendant membership target is inaccessible"))?;
    Ok((resolved, identity(opened.as_raw_fd())?))
}

fn parse_device_number(bytes: &[u8]) -> Result<(u32, u32), UsbError> {
    let token = ascii_token(bytes, 21)?;
    let text =
        std::str::from_utf8(token).map_err(|_| unavailable("invalid descendant dev value"))?;
    let (major, minor) = text
        .split_once(':')
        .ok_or_else(|| unavailable("invalid descendant dev value"))?;
    if major.is_empty()
        || minor.is_empty()
        || major.bytes().any(|byte| !byte.is_ascii_digit())
        || minor.bytes().any(|byte| !byte.is_ascii_digit())
    {
        return Err(unavailable("invalid descendant dev value"));
    }
    Ok((
        major
            .parse()
            .map_err(|_| unavailable("descendant dev major is out of range"))?,
        minor
            .parse()
            .map_err(|_| unavailable("descendant dev minor is out of range"))?,
    ))
}

fn read_optional_attribute(
    directory: RawFd,
    name: &CStr,
    roots: &CheckedRoots,
    limit: usize,
) -> Result<Option<Vec<u8>>, UsbError> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: directory/name and output storage are valid.
    if unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(None)
        } else {
            Err(io_unavailable(
                "cannot inspect optional sysfs attribute",
                error,
            ))
        };
    }
    read_attribute(directory, name, roots, limit).map(Some)
}

fn read_attribute(
    directory: RawFd,
    name: &CStr,
    roots: &CheckedRoots,
    limit: usize,
) -> Result<Vec<u8>, UsbError> {
    #[cfg(test)]
    let open_effect = |flags, stage, opened| {
        if let Some(hook) = &roots.hook {
            hook(
                FixtureHookPoint::AttributeDataOpen { flags, stage },
                name,
                Some(opened),
            );
        }
    };
    read_attribute_inner(
        directory,
        name,
        AttributeAuthority {
            expected_uid: roots.expected_uid,
            expected_filesystem_type: roots.expected_filesystem_type,
            root_device: roots.root_device,
            observed_filesystem_type: None,
        },
        limit,
        AttributeReadHooks {
            metadata: None,
            opened_metadata: None,
            preopen: None,
            open_effect: {
                #[cfg(test)]
                {
                    Some(&open_effect)
                }
                #[cfg(not(test))]
                {
                    None
                }
            },
            open_stage: AttributeOpenStage::AfterTypeCheck,
        },
    )
}

#[derive(Clone, Copy)]
struct AttributeAuthority {
    expected_uid: u32,
    expected_filesystem_type: Option<u64>,
    root_device: libc::dev_t,
    observed_filesystem_type: Option<u64>,
}

#[cfg(test)]
fn read_attribute_with_authority_hooks(
    directory: RawFd,
    name: &CStr,
    expected_uid: u32,
    root_device: libc::dev_t,
    observed_filesystem_type: u64,
    metadata_hook: Option<&dyn Fn(&mut libc::stat)>,
) -> Result<Vec<u8>, UsbError> {
    read_attribute_inner(
        directory,
        name,
        AttributeAuthority {
            expected_uid,
            expected_filesystem_type: Some(SYSFS_MAGIC_U64),
            root_device,
            observed_filesystem_type: Some(observed_filesystem_type),
        },
        ATTRIBUTE_LIMIT,
        AttributeReadHooks {
            metadata: metadata_hook,
            opened_metadata: metadata_hook,
            preopen: None,
            open_effect: None,
            open_stage: AttributeOpenStage::AfterTypeCheck,
        },
    )
}

#[cfg(test)]
fn read_attribute_with_hooks(
    directory: RawFd,
    name: &CStr,
    expected_uid: u32,
    limit: usize,
    metadata_hook: Option<&dyn Fn(&mut libc::stat)>,
    preopen_hook: Option<&dyn Fn()>,
) -> Result<Vec<u8>, UsbError> {
    let root_device = fstat(directory)?.st_dev;
    read_attribute_inner(
        directory,
        name,
        AttributeAuthority {
            expected_uid,
            expected_filesystem_type: Some(SYSFS_MAGIC_U64),
            root_device,
            observed_filesystem_type: None,
        },
        limit,
        AttributeReadHooks {
            metadata: metadata_hook,
            opened_metadata: None,
            preopen: preopen_hook,
            open_effect: None,
            open_stage: AttributeOpenStage::AfterTypeCheck,
        },
    )
}

struct AttributeReadHooks<'a> {
    metadata: Option<&'a dyn Fn(&mut libc::stat)>,
    opened_metadata: Option<&'a dyn Fn(&mut libc::stat)>,
    preopen: Option<&'a dyn Fn()>,
    open_effect: Option<&'a dyn Fn(i32, AttributeOpenStage, RawFd)>,
    open_stage: AttributeOpenStage,
}

fn read_attribute_inner(
    directory: RawFd,
    name: &CStr,
    authority: AttributeAuthority,
    limit: usize,
    hooks: AttributeReadHooks<'_>,
) -> Result<Vec<u8>, UsbError> {
    let mut file = if hooks.open_stage == AttributeOpenStage::BeforeTypeCheck {
        Some(open_attribute_data(
            directory,
            name,
            hooks.open_stage,
            hooks.open_effect,
        )?)
    } else {
        None
    };
    let mut before = statat(directory, name)?;
    if let Some(hook) = hooks.metadata {
        hook(&mut before);
    }
    if !acceptable_attribute_metadata(&before, authority.expected_uid) {
        return Err(unavailable(format!(
            "sysfs attribute {:?} has unsafe metadata",
            name.to_bytes()
        )));
    }
    if let Some(hook) = hooks.preopen {
        hook();
    }
    let mut file = match file.take() {
        Some(file) => file,
        None => open_attribute_data(directory, name, hooks.open_stage, hooks.open_effect)?,
    };
    let mut after = fstat(file.as_raw_fd())?;
    if let Some(hook) = hooks.opened_metadata {
        hook(&mut after);
    }
    let observed_filesystem_type = authority.observed_filesystem_type.unwrap_or(
        if let Some(value) = authority.expected_filesystem_type {
            value
        } else {
            filesystem_type(file.as_raw_fd())?
        },
    );
    if after.st_dev != before.st_dev
        || after.st_ino != before.st_ino
        || after.st_dev != authority.root_device
        || !acceptable_attribute_metadata(&after, authority.expected_uid)
        || observed_filesystem_type != SYSFS_MAGIC_U64
    {
        return Err(unavailable(
            "sysfs attribute changed or lacks kernel-filesystem authority",
        ));
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| io_unavailable("cannot read sysfs attribute", error))?;
    if bytes.len() > limit {
        return Err(unavailable("sysfs attribute is oversized"));
    }
    Ok(bytes)
}

fn open_attribute_data(
    directory: RawFd,
    name: &CStr,
    stage: AttributeOpenStage,
    open_effect: Option<&dyn Fn(i32, AttributeOpenStage, RawFd)>,
) -> Result<File, UsbError> {
    // SAFETY: directory/name are retained; the actual flags prohibit links and blocking on
    // special files. The caller identity-checks the returned descriptor before any read.
    let fd = unsafe { libc::openat(directory, name.as_ptr(), ATTRIBUTE_FLAGS) };
    if fd < 0 {
        return Err(io_unavailable(
            "cannot open checked sysfs attribute",
            std::io::Error::last_os_error(),
        ));
    }
    if let Some(effect) = open_effect {
        effect(ATTRIBUTE_FLAGS, stage, fd);
    }
    // SAFETY: openat returned one owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn acceptable_attribute_metadata(stat: &libc::stat, expected_uid: u32) -> bool {
    stat.st_mode & libc::S_IFMT == libc::S_IFREG
        && stat.st_uid == expected_uid
        && stat.st_mode & 0o022 == 0
        && stat.st_nlink == 1
}

fn ascii_token(bytes: &[u8], maximum: usize) -> Result<&[u8], UsbError> {
    if bytes.iter().any(|byte| !byte.is_ascii()) {
        return Err(unavailable("attribute contains non-ASCII data"));
    }
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |index| index + 1);
    let token = &bytes[start..end];
    if token.is_empty()
        || token.len() > maximum
        || token
            .iter()
            .any(|byte| byte.is_ascii_whitespace() || *byte == 0)
    {
        return Err(unavailable("attribute does not contain one bounded token"));
    }
    Ok(token)
}

fn parse_fixed_hex_u16(bytes: &[u8]) -> Result<u16, UsbError> {
    let token = ascii_token(bytes, 4)?;
    if token.len() != 4 || !token.iter().all(u8::is_ascii_hexdigit) {
        return Err(unavailable("USB hexadecimal attribute has invalid width"));
    }
    u16::from_str_radix(std::str::from_utf8(token).expect("ASCII token"), 16)
        .map_err(|_| unavailable("USB hexadecimal attribute is invalid"))
}

fn parse_fixed_hex_u8(bytes: &[u8]) -> Result<u8, UsbError> {
    let token = ascii_token(bytes, 2)?;
    if token.len() != 2 || !token.iter().all(u8::is_ascii_hexdigit) {
        return Err(unavailable("USB hexadecimal attribute has invalid width"));
    }
    u8::from_str_radix(std::str::from_utf8(token).expect("ASCII token"), 16)
        .map_err(|_| unavailable("USB hexadecimal attribute is invalid"))
}

fn parse_decimal_u16(bytes: &[u8]) -> Result<u16, UsbError> {
    let token = ascii_token(bytes, 5)?;
    if !token.iter().all(u8::is_ascii_digit) {
        return Err(unavailable("USB decimal attribute is invalid"));
    }
    std::str::from_utf8(token)
        .expect("ASCII token")
        .parse::<u16>()
        .map_err(|_| unavailable("USB decimal attribute is out of range"))
}

fn parse_decimal_u8(bytes: &[u8], positive: bool) -> Result<u8, UsbError> {
    let token = ascii_token(bytes, 3)?;
    if !token.iter().all(u8::is_ascii_digit) {
        return Err(unavailable("USB decimal attribute is invalid"));
    }
    let value = std::str::from_utf8(token)
        .expect("ASCII token")
        .parse::<u8>()
        .map_err(|_| unavailable("USB decimal attribute is out of range"))?;
    if positive && value == 0 {
        return Err(unavailable("USB decimal attribute must be positive"));
    }
    Ok(value)
}

fn parse_speed(bytes: &[u8]) -> Result<UsbSpeed, UsbError> {
    match ascii_token(bytes, 5)? {
        b"1.5" => Ok(UsbSpeed::Low),
        b"12" => Ok(UsbSpeed::Full),
        b"480" => Ok(UsbSpeed::High),
        b"5000" => Ok(UsbSpeed::Super),
        // Linux reports the aggregate rate for USB 3.2 Gen 2x2.
        b"10000" | b"20000" => Ok(UsbSpeed::SuperPlus),
        _ => Err(unavailable("USB speed is unsupported")),
    }
}

fn open_checked_root(
    path: &Path,
    expected_uid: u32,
    expected_filesystem_type: Option<u64>,
) -> Result<OwnedFd, UsbError> {
    if expected_filesystem_type.is_none() {
        if path != Path::new("/sys") {
            return Err(unavailable("production sysfs root is not fixed"));
        }
        // SAFETY: this is the fixed root anchor and the flags reject links.
        let root = unsafe {
            libc::open(
                c"/".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if root < 0 {
            return Err(io_unavailable(
                "cannot open fixed root anchor",
                std::io::Error::last_os_error(),
            ));
        }
        // SAFETY: open returned one owned descriptor.
        let root = unsafe { OwnedFd::from_raw_fd(root) };
        validate_directory_metadata(root.as_raw_fd(), expected_uid)?;
        // `/sys` is a mount boundary and need not share `/`'s st_dev. Establish authority and
        // the retained root device from the opened sysfs directory itself; descendants must match.
        let fd = unsafe {
            libc::openat(
                root.as_raw_fd(),
                c"sys".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io_unavailable(
                "cannot open fixed sysfs root",
                std::io::Error::last_os_error(),
            ));
        }
        let sys = unsafe { OwnedFd::from_raw_fd(fd) };
        let root_facts = fstat(root.as_raw_fd())?;
        let sys_facts = fstat(sys.as_raw_fd())?;
        validate_sysfs_mount_boundary(
            &root_facts,
            &sys_facts,
            expected_uid,
            filesystem_type(sys.as_raw_fd())?,
        )?;
        return Ok(sys);
    }
    let path = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| unavailable("sysfs root path contains NUL"))?;
    // SAFETY: fixture path is NUL-terminated and flags reject a final link.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io_unavailable(
            "cannot open checked sysfs root",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: open returned one owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let root_device = fstat(fd.as_raw_fd())?.st_dev;
    validate_directory(
        fd.as_raw_fd(),
        expected_uid,
        expected_filesystem_type,
        root_device,
    )?;
    Ok(fd)
}

fn open_relative_dir(
    root: RawFd,
    path: &Path,
    expected_uid: u32,
    expected_filesystem_type: Option<u64>,
) -> Result<OwnedFd, UsbError> {
    let duplicate = unsafe { libc::fcntl(root, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return Err(io_unavailable(
            "cannot duplicate checked sysfs root",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: fcntl returned one owned descriptor.
    let mut current = unsafe { OwnedFd::from_raw_fd(duplicate) };
    for component in path.components() {
        let Component::Normal(component) = component else {
            return Err(unavailable("unsafe sysfs path component"));
        };
        current = open_component_dir_os(
            current.as_raw_fd(),
            component,
            expected_uid,
            expected_filesystem_type,
        )?;
    }
    Ok(current)
}

fn open_component_dir(
    parent: RawFd,
    name: &str,
    expected_uid: u32,
    expected_filesystem_type: Option<u64>,
) -> Result<OwnedFd, UsbError> {
    open_component_dir_os(
        parent,
        std::ffi::OsStr::new(name),
        expected_uid,
        expected_filesystem_type,
    )
}

fn open_component_dir_os(
    parent: RawFd,
    name: &std::ffi::OsStr,
    expected_uid: u32,
    expected_filesystem_type: Option<u64>,
) -> Result<OwnedFd, UsbError> {
    let name = CString::new(name.as_encoded_bytes())
        .map_err(|_| unavailable("sysfs component contains NUL"))?;
    // SAFETY: parent/name are valid and flags reject links.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io_unavailable(
            "cannot open checked sysfs directory",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: openat returned one owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let root_device = fstat(parent)?.st_dev;
    validate_directory(
        fd.as_raw_fd(),
        expected_uid,
        expected_filesystem_type,
        root_device,
    )?;
    Ok(fd)
}

fn validate_sysfs_mount_boundary(
    _slash: &libc::stat,
    sys: &libc::stat,
    expected_uid: u32,
    observed_filesystem_type: u64,
) -> Result<libc::dev_t, UsbError> {
    let root_device = sys.st_dev;
    if !acceptable_directory_metadata(sys, expected_uid, root_device, observed_filesystem_type) {
        return Err(unavailable(
            "sysfs mount root lacks kernel-filesystem authority",
        ));
    }
    Ok(root_device)
}

fn validate_directory_metadata(fd: RawFd, expected_uid: u32) -> Result<(), UsbError> {
    let stat = fstat(fd)?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR
        || stat.st_uid != expected_uid
        || stat.st_mode & 0o022 != 0
    {
        return Err(unavailable("checked root directory has unsafe metadata"));
    }
    Ok(())
}

fn validate_directory(
    fd: RawFd,
    expected_uid: u32,
    expected_filesystem_type: Option<u64>,
    root_device: libc::dev_t,
) -> Result<(), UsbError> {
    let stat = fstat(fd)?;
    let observed_filesystem_type = if let Some(value) = expected_filesystem_type {
        value
    } else {
        filesystem_type(fd)?
    };
    if !acceptable_directory_metadata(&stat, expected_uid, root_device, observed_filesystem_type) {
        return Err(unavailable(
            "sysfs directory lacks kernel-filesystem authority",
        ));
    }
    Ok(())
}

fn acceptable_directory_metadata(
    stat: &libc::stat,
    expected_uid: u32,
    root_device: libc::dev_t,
    observed_filesystem_type: u64,
) -> bool {
    stat.st_mode & libc::S_IFMT == libc::S_IFDIR
        && stat.st_uid == expected_uid
        && stat.st_mode & 0o022 == 0
        && stat.st_dev == root_device
        && observed_filesystem_type == SYSFS_MAGIC_U64
}

fn filesystem_type(fd: RawFd) -> Result<u64, UsbError> {
    let mut facts = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fd is retained and the output points to writable storage.
    if unsafe { libc::fstatfs(fd, facts.as_mut_ptr()) } != 0 {
        return Err(io_unavailable(
            "cannot inspect sysfs filesystem type",
            std::io::Error::last_os_error(),
        ));
    }
    // Widen both libc representations (`__fsword_t` on glibc and `c_ulong` on musl).
    Ok(unsafe { facts.assume_init() }.f_type as u64)
}

fn statat(directory: RawFd, name: &CStr) -> Result<libc::stat, UsbError> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: directory/name and output storage are valid.
    if unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io_unavailable(
            "cannot inspect sysfs entry",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: fstatat initialized storage on success.
    Ok(unsafe { stat.assume_init() })
}

fn fstat(fd: RawFd) -> Result<libc::stat, UsbError> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fd and output storage are valid.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return Err(io_unavailable(
            "cannot inspect opened sysfs object",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: fstat initialized storage on success.
    Ok(unsafe { stat.assume_init() })
}

fn identity(fd: RawFd) -> Result<KernelObjectIdentity, UsbError> {
    let stat = fstat(fd)?;
    Ok(KernelObjectIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    })
}

fn directory_names(directory: RawFd, maximum: usize) -> Result<Vec<OsString>, UsbError> {
    // SAFETY: opening `.` beneath the retained descriptor creates an independent directory
    // description, so repeated complete enumerations do not share a directory offset.
    let duplicate = unsafe {
        libc::openat(
            directory,
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if duplicate < 0 {
        return Err(io_unavailable(
            "cannot reopen sysfs directory for enumeration",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: fdopendir consumes the independent descriptor on success.
    let stream = unsafe { libc::fdopendir(duplicate) };
    if stream.is_null() {
        // SAFETY: fdopendir did not consume the descriptor on failure.
        unsafe { libc::close(duplicate) };
        return Err(io_unavailable(
            "cannot enumerate sysfs directory",
            std::io::Error::last_os_error(),
        ));
    }
    let mut result = Vec::new();
    loop {
        set_errno(0);
        // SAFETY: stream remains live until closed below.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            if errno() != 0 {
                // SAFETY: stream owns its descriptor.
                unsafe { libc::closedir(stream) };
                return Err(io_unavailable(
                    "cannot enumerate complete sysfs directory",
                    std::io::Error::from_raw_os_error(errno()),
                ));
            }
            break;
        }
        // SAFETY: d_name is NUL-terminated by readdir.
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if bytes != b"." && bytes != b".." {
            if result.len() >= maximum {
                // SAFETY: stream owns its descriptor.
                unsafe { libc::closedir(stream) };
                return Err(unavailable("sysfs directory enumeration exceeds its bound"));
            }
            result.push(OsString::from_vec(bytes.to_vec()));
        }
    }
    // SAFETY: stream owns its descriptor.
    if unsafe { libc::closedir(stream) } != 0 {
        return Err(io_unavailable(
            "cannot close sysfs directory enumeration",
            std::io::Error::last_os_error(),
        ));
    }
    result.sort();
    Ok(result)
}

fn readlinkat(directory: RawFd, name: &str) -> Result<PathBuf, std::io::Error> {
    let name = CString::new(name)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in link name"))?;
    let mut bytes = vec![0_u8; libc::PATH_MAX as usize + 1];
    // SAFETY: inputs point to valid storage and readlinkat does not NUL-terminate.
    let length = unsafe {
        libc::readlinkat(
            directory,
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if length < 0 {
        return Err(std::io::Error::last_os_error());
    }
    bytes.truncate(length as usize);
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn resolve_link(sys_root: &Path, parent: &Path, target: &Path) -> Option<PathBuf> {
    let combined = if target.is_absolute() {
        target.strip_prefix(sys_root).ok()?.to_path_buf()
    } else {
        parent.join(target)
    };
    let mut result = PathBuf::new();
    for component in combined.components() {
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

#[cfg(any(target_env = "gnu", target_env = "musl"))]
fn set_errno(value: i32) {
    // SAFETY: libc exposes thread-local errno through this target's supported accessor.
    unsafe { *libc::__errno_location() = value };
}

#[cfg(any(target_env = "gnu", target_env = "musl"))]
fn errno() -> i32 {
    // SAFETY: reading thread-local errno has no preconditions.
    unsafe { *libc::__errno_location() }
}

fn valid_driver_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Clone, Copy)]
enum PacketRule {
    Exact(u16),
    OneOf(&'static [u16]),
    AtMost(u16),
    Unsupported,
}

#[derive(Clone, Copy)]
enum IntervalRule {
    Any,
    NonZero,
    TenOrMore,
    OneTo16,
    AtMost16,
}

#[derive(Clone, Copy)]
struct EndpointLayoutRule {
    speed: UsbSpeed,
    transfer: u8,
    packet: PacketRule,
    interval: IntervalRule,
}

// USB 2.0 §9.6.6 and USB 3.2 §9.6.7, following Linux
// drivers/usb/core/config.c:usb_parse_endpoint. Linux retains these endpoint descriptors and
// warns/fixes its parsed copy when packet size or interval disagrees, so every row below records a
// deviation rather than becoming capture admission. Low-speed bulk/isochronous are likewise
// retained as an unsupported packet-layout deviation for later policy.
const ENDPOINT_LAYOUT_RULES: &[EndpointLayoutRule] = &[
    EndpointLayoutRule {
        speed: UsbSpeed::Low,
        transfer: 0,
        packet: PacketRule::Exact(8),
        interval: IntervalRule::Any,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Low,
        transfer: 1,
        packet: PacketRule::Unsupported,
        interval: IntervalRule::OneTo16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Low,
        transfer: 2,
        packet: PacketRule::Unsupported,
        interval: IntervalRule::Any,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Low,
        transfer: 3,
        packet: PacketRule::AtMost(8),
        interval: IntervalRule::TenOrMore,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Full,
        transfer: 0,
        packet: PacketRule::OneOf(&[8, 16, 32, 64]),
        interval: IntervalRule::Any,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Full,
        transfer: 1,
        packet: PacketRule::AtMost(1023),
        interval: IntervalRule::OneTo16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Full,
        transfer: 2,
        packet: PacketRule::OneOf(&[8, 16, 32, 64]),
        interval: IntervalRule::Any,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Full,
        transfer: 3,
        packet: PacketRule::AtMost(64),
        interval: IntervalRule::NonZero,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::High,
        transfer: 0,
        packet: PacketRule::Exact(64),
        interval: IntervalRule::Any,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::High,
        transfer: 1,
        packet: PacketRule::AtMost(1024),
        interval: IntervalRule::OneTo16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::High,
        transfer: 2,
        packet: PacketRule::Exact(512),
        interval: IntervalRule::Any,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::High,
        transfer: 3,
        packet: PacketRule::AtMost(1024),
        interval: IntervalRule::OneTo16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Super,
        transfer: 0,
        packet: PacketRule::Exact(512),
        interval: IntervalRule::Any,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Super,
        transfer: 1,
        packet: PacketRule::AtMost(1024),
        interval: IntervalRule::OneTo16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Super,
        transfer: 2,
        packet: PacketRule::Exact(1024),
        interval: IntervalRule::AtMost16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::Super,
        transfer: 3,
        packet: PacketRule::AtMost(1024),
        interval: IntervalRule::OneTo16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::SuperPlus,
        transfer: 0,
        packet: PacketRule::Exact(512),
        interval: IntervalRule::Any,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::SuperPlus,
        transfer: 1,
        packet: PacketRule::AtMost(1024),
        interval: IntervalRule::OneTo16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::SuperPlus,
        transfer: 2,
        packet: PacketRule::Exact(1024),
        interval: IntervalRule::AtMost16,
    },
    EndpointLayoutRule {
        speed: UsbSpeed::SuperPlus,
        transfer: 3,
        packet: PacketRule::AtMost(1024),
        interval: IntervalRule::OneTo16,
    },
];

fn endpoint_deviations(
    speed: UsbSpeed,
    endpoint: &EndpointEvidence,
) -> Result<Vec<EndpointDeviation>, UsbError> {
    let transfer = endpoint.attributes & 0x03;
    let packet = endpoint.max_packet_size & 0x07ff;
    let multiplier = (endpoint.max_packet_size >> 11) & 0x03;
    // usb_parse_endpoint refuses structurally invalid endpoint numbers and a zero payload.
    // High-speed periodic transaction value 3 is reserved. Other transfer-specific attribute and
    // wMaxPacketSize bits are retained because Linux masks, ignores, warns about, or fixes those
    // determinate values. usb_parse_ss_endpoint_companion supplies the SuperSpeed layout;
    // missing/extra companions are refused because the evidence cannot reconstruct their pairing.
    if endpoint.address & 0x0f == 0
        || endpoint.address & 0x70 != 0
        || packet == 0
        || (matches!(speed, UsbSpeed::High) && matches!(transfer, 1 | 3) && multiplier == 3)
        || matches!(speed, UsbSpeed::Super | UsbSpeed::SuperPlus) != endpoint.companion.is_some()
    {
        return Err(unavailable("USB endpoint layout is malformed or ambiguous"));
    }

    let rule = ENDPOINT_LAYOUT_RULES
        .iter()
        .find(|rule| rule.speed == speed && rule.transfer == transfer)
        .ok_or_else(|| unavailable("USB endpoint classification row is missing"))?;
    let mut result = BTreeSet::new();
    let packet_valid = match rule.packet {
        PacketRule::Exact(expected) => packet == expected,
        PacketRule::OneOf(expected) => expected.contains(&packet),
        PacketRule::AtMost(maximum) => packet <= maximum,
        PacketRule::Unsupported => false,
    };
    if !packet_valid {
        result.insert(EndpointDeviation::PacketSizeOutOfRange);
    }
    if multiplier != 0 && !matches!(speed, UsbSpeed::High) {
        result.insert(EndpointDeviation::MultiplierAtWrongSpeed);
    }
    if multiplier != 0 && !matches!(transfer, 1 | 3) {
        result.insert(EndpointDeviation::MultiplierAtWrongTransfer);
    }
    let allowed_attributes = match (speed, transfer) {
        (_, 1) => 0x3f,
        (UsbSpeed::Super | UsbSpeed::SuperPlus, 3) => 0x13,
        _ => 0x03,
    };
    if endpoint.attributes & !allowed_attributes != 0 {
        result.insert(EndpointDeviation::AttributesReserved);
    }
    if endpoint.max_packet_size & 0xe000 != 0 {
        result.insert(EndpointDeviation::ReservedPacketBits);
    }
    if transfer == 1 && endpoint.attributes & 0x30 == 0x30 {
        result.insert(EndpointDeviation::IsochronousUsageReserved);
    }
    let interval_valid = match rule.interval {
        IntervalRule::Any => true,
        IntervalRule::NonZero => endpoint.interval != 0,
        IntervalRule::TenOrMore => endpoint.interval >= 10,
        IntervalRule::OneTo16 => (1..=16).contains(&endpoint.interval),
        IntervalRule::AtMost16 => endpoint.interval <= 16,
    };
    if !interval_valid {
        result.insert(EndpointDeviation::IntervalOutOfRange);
    }
    if let Some(companion) = endpoint.companion {
        // usb_parse_ss_endpoint_companion warns and fixes these value discrepancies in its parsed
        // copy; raw evidence therefore records all of them. Control burst must be zero; bulk and
        // control wBytesPerInterval are reserved zero; bulk streams, isochronous mult, and all
        // remaining attribute bits are transfer-specific rows.
        if companion.max_burst > 15 {
            result.insert(EndpointDeviation::CompanionMaxBurstOutOfRange);
        }
        if transfer == 0 && companion.max_burst != 0 {
            result.insert(EndpointDeviation::CompanionControlBurstNonzero);
        }
        match transfer {
            2 => {
                if companion.attributes & 0x1f > 16 {
                    result.insert(EndpointDeviation::CompanionStreamsOutOfRange);
                }
                if companion.attributes & 0xe0 != 0 {
                    result.insert(EndpointDeviation::CompanionReservedBits);
                }
            }
            1 => {
                if companion.attributes & 0x03 > 2 {
                    result.insert(EndpointDeviation::CompanionMultOutOfRange);
                }
                if companion.attributes & 0xfc != 0 {
                    result.insert(EndpointDeviation::CompanionReservedBits);
                }
            }
            _ if companion.attributes != 0 => {
                result.insert(EndpointDeviation::CompanionReservedBits);
            }
            _ => {}
        }
        let bursts = u32::from(companion.max_burst) + 1;
        let mult = if transfer == 1 {
            u32::from(companion.attributes & 0x03) + 1
        } else {
            1
        };
        let maximum = u32::from(packet) * bursts * mult;
        if (matches!(transfer, 1 | 3)
            && (companion.bytes_per_interval == 0
                || u32::from(companion.bytes_per_interval) > maximum))
            || (matches!(transfer, 0 | 2) && companion.bytes_per_interval != 0)
        {
            result.insert(EndpointDeviation::BytesPerIntervalOutOfRange);
        }
    }
    Ok(result.into_iter().collect())
}

fn configuration_retained_length(configuration: &ConfigurationEvidence) -> Option<u16> {
    let mut length = 9_u32;
    length += u32::try_from(configuration.iads.len()).ok()? * 8;
    length += configuration
        .opaque_descriptors
        .iter()
        .map(|descriptor| u32::from(descriptor.length))
        .sum::<u32>();
    for interface in &configuration.interfaces {
        length += 9;
        length += interface
            .endpoints
            .iter()
            .map(|endpoint| u32::from(endpoint.descriptor_length))
            .sum::<u32>();
        length += u32::try_from(
            interface
                .endpoints
                .iter()
                .filter(|endpoint| endpoint.companion.is_some())
                .count(),
        )
        .ok()?
            * 6;
        length += interface
            .opaque_descriptors
            .iter()
            .map(|descriptor| u32::from(descriptor.length))
            .sum::<u32>();
        if let Some(cdc) = &interface.cdc_union {
            length += u32::from(cdc.header_bcd_cdc.is_some()) * 5;
            length += u32::from(cdc.call_management.is_some()) * 5;
            length += u32::from(cdc.acm_capabilities.is_some()) * 4;
            if !cdc.slave_interfaces.is_empty() {
                length += 4 + u32::try_from(cdc.slave_interfaces.len()).ok()?;
            }
            length += u32::from(cdc.ethernet.is_some()) * 13;
        }
    }
    u16::try_from(length).ok()
}

pub(crate) fn validate_root_snapshot(snapshot: &RootSnapshot) -> Result<(), UsbError> {
    if snapshot.descriptors.is_empty() || snapshot.descriptors.len() > DESCRIPTOR_LIMIT {
        return Err(unavailable(
            "root snapshot raw descriptors exceed their budget",
        ));
    }
    let reparsed = parse_descriptors(
        &snapshot.descriptors,
        snapshot.configuration_value,
        &snapshot.incarnation,
        snapshot.device_subclass,
        snapshot.device_protocol,
        snapshot.speed,
    )?;
    let mut normalized = snapshot.configurations.clone();
    for configuration in &mut normalized {
        for interface in &mut configuration.interfaces {
            interface.name.clear();
            interface.driver = None;
        }
    }
    if normalized != reparsed.configurations {
        return Err(unavailable(
            "root snapshot descriptor evidence was not derived from raw bytes",
        ));
    }
    if snapshot.configuration_value == 0
        || snapshot.interface_count == 0
        || usize::from(snapshot.interface_count) > MAX_INTERFACES_PER_DEVICE
        || snapshot.configuration_count == 0
        || snapshot.configuration_count != snapshot.incarnation.descriptors.configuration_count
        || snapshot.configurations.len() != usize::from(snapshot.configuration_count)
        || snapshot
            .configurations
            .windows(2)
            .any(|pair| pair[0].value >= pair[1].value)
        || snapshot.declared_descendant_count as usize != snapshot.descendant_objects.len()
        || snapshot
            .descendant_objects
            .windows(2)
            .any(|pair| pair[0].origin >= pair[1].origin)
    {
        return Err(unavailable("root snapshot is incomplete or non-canonical"));
    }
    let active = snapshot
        .configurations
        .iter()
        .find(|configuration| configuration.value == snapshot.configuration_value)
        .ok_or_else(|| unavailable("root snapshot lacks its active configuration"))?;
    if active.interfaces != snapshot.interfaces
        || active.declared_interface_count != snapshot.interface_count
        || snapshot.interfaces.is_empty()
    {
        return Err(unavailable(
            "root snapshot active configuration is inconsistent",
        ));
    }

    for configuration in &snapshot.configurations {
        let numbers: BTreeSet<_> = configuration
            .interfaces
            .iter()
            .map(|value| value.number)
            .collect();
        if configuration.value == 0
            || numbers.len() != usize::from(configuration.declared_interface_count)
            || numbers.len() > MAX_INTERFACES_PER_DEVICE
            || configuration.interfaces.is_empty()
            || configuration_retained_length(configuration) != Some(configuration.total_length)
            || (configuration.value != snapshot.configuration_value
                && configuration
                    .interfaces
                    .iter()
                    .any(|interface| !interface.name.is_empty() || interface.driver.is_some()))
            || (configuration.value == snapshot.configuration_value
                && configuration
                    .interfaces
                    .iter()
                    .any(|interface| interface.name.is_empty() && interface.driver.is_some()))
            || configuration.interfaces.windows(2).any(|pair| {
                (pair[0].number, pair[0].alternate_setting)
                    >= (pair[1].number, pair[1].alternate_setting)
            })
            || !valid_opaque_descriptors(&configuration.opaque_descriptors, None)
        {
            return Err(unavailable("root snapshot configuration is incomplete"));
        }
        for (index, iad) in configuration.iads.iter().enumerate() {
            let Some(end) = iad.first_interface.checked_add(iad.interface_count) else {
                return Err(unavailable("root snapshot IAD range overflows"));
            };
            if iad.interface_count == 0
                || (iad.first_interface..end).any(|number| !numbers.contains(&number))
                || configuration.iads[..index].iter().any(|prior| {
                    let prior_end = prior.first_interface + prior.interface_count;
                    iad.first_interface < prior_end && prior.first_interface < end
                })
            {
                return Err(unavailable("root snapshot IAD evidence is invalid"));
            }
        }
        for interface in &configuration.interfaces {
            let expected_iad = configuration.iads.iter().copied().find(|iad| {
                interface.number >= iad.first_interface
                    && interface.number < iad.first_interface + iad.interface_count
            });
            let known_cdc = interface.cdc_union.as_ref().map_or(0_usize, |cdc| {
                usize::from(cdc.header_bcd_cdc.is_some())
                    + usize::from(cdc.call_management.is_some())
                    + usize::from(cdc.acm_capabilities.is_some())
                    + usize::from(!cdc.slave_interfaces.is_empty())
                    + usize::from(cdc.ethernet.is_some())
            });
            let opaque_cdc = if interface.class == 0x02 {
                interface
                    .opaque_descriptors
                    .iter()
                    .filter(|descriptor| descriptor.descriptor_type == 0x24)
                    .count()
            } else {
                0
            };
            if interface.configuration_value != configuration.value
                || interface.endpoints.len() != usize::from(interface.declared_endpoint_count)
                || usize::from(interface.declared_cdc_descriptor_count) != known_cdc + opaque_cdc
                || interface.iad != expected_iad
                || !valid_opaque_descriptors(
                    &interface.opaque_descriptors,
                    Some((interface.number, interface.alternate_setting)),
                )
                || interface
                    .endpoints
                    .iter()
                    .enumerate()
                    .any(|(index, endpoint)| {
                        endpoint.address & 0x0f == 0
                            || !matches!(endpoint.descriptor_length, 7 | 9)
                            || usize::from(endpoint.descriptor_length)
                                != 7 + endpoint.audio_extension.len()
                            || (endpoint.descriptor_length == 9 && interface.class != 0x01)
                            || endpoint.address & 0x70 != 0
                            || endpoint.max_packet_size & 0x07ff == 0
                            || interface.endpoints[..index]
                                .iter()
                                .any(|prior| prior.address == endpoint.address)
                            || endpoint_deviations(snapshot.speed, endpoint).ok().as_ref()
                                != Some(&endpoint.deviations)
                    })
            {
                return Err(unavailable("root snapshot interface evidence is invalid"));
            }
            if let Some(cdc) = &interface.cdc_union {
                let mut slaves = BTreeSet::new();
                if (!cdc.slave_interfaces.is_empty()
                    && (cdc.master_interface != interface.number
                        || cdc.slave_interfaces.iter().any(|number| {
                            *number == cdc.master_interface
                                || !numbers.contains(number)
                                || !slaves.insert(*number)
                        })))
                    || cdc
                        .call_management
                        .is_some_and(|(_, data)| !numbers.contains(&data))
                {
                    return Err(unavailable("root snapshot CDC evidence is invalid"));
                }
            }
        }
    }

    let mut current = BTreeSet::new();
    for interface in &snapshot.interfaces {
        if interface.name.is_empty() {
            continue;
        }
        let parsed = parse_interface_name(&interface.name, &snapshot.incarnation.busid)?
            .ok_or_else(|| unavailable("root snapshot interface name is invented"))?;
        if parsed != (snapshot.configuration_value, interface.number)
            || !current.insert(interface.number)
        {
            return Err(unavailable(
                "root snapshot current interface membership is invalid",
            ));
        }
    }
    if current.len() != usize::from(snapshot.interface_count)
        || snapshot.drivers.interfaces.len() != current.len()
        || snapshot.original_binding_names() != snapshot.driver_binding_names()
    {
        return Err(unavailable(
            "root snapshot binding membership is incomplete",
        ));
    }

    let mut saved_by_name = std::collections::BTreeMap::new();
    let mut identities = BTreeSet::new();
    let root_device = snapshot.incarnation.kernel_object.device;
    for target in &snapshot.saved_driver_targets {
        if !valid_driver_name(&target.driver)
            || target.object.device != root_device
            || target.object.inode == 0
            || saved_by_name
                .insert(target.driver.as_str(), target.object)
                .is_some()
            || !identities.insert((target.object.device, target.object.inode))
        {
            return Err(unavailable(
                "root snapshot driver target evidence is ambiguous",
            ));
        }
    }
    let observed_drivers: BTreeSet<_> = snapshot
        .drivers
        .device_driver
        .iter()
        .chain(
            snapshot
                .drivers
                .interfaces
                .iter()
                .filter_map(|value| value.driver.as_ref()),
        )
        .map(String::as_str)
        .collect();
    if observed_drivers != saved_by_name.keys().copied().collect() {
        return Err(unavailable(
            "root snapshot saved targets do not match observed bindings",
        ));
    }

    let device_prefix = Path::new("devices").join(&snapshot.incarnation.topology_path);
    if !canonical_relative_path(&device_prefix) {
        return Err(unavailable("root snapshot device path is not canonical"));
    }
    if snapshot.descendant_objects.iter().any(|descendant| {
        let origin = Path::new(&descendant.origin);
        let relationship = Path::new(&descendant.relationship);
        let confined = canonical_relative_path(origin)
            && canonical_relative_path(relationship)
            && origin.starts_with(&device_prefix)
            && origin != device_prefix;
        let relationship_valid = match descendant.kind {
            DescendantKind::MembershipLink => {
                let expected_name = match descendant.relationship_kind {
                    DescendantRelationship::Driver => "driver",
                    DescendantRelationship::Subsystem => "subsystem",
                };
                origin.file_name().and_then(|name| name.to_str()) == Some(expected_name)
                    && match descendant.relationship_kind {
                        DescendantRelationship::Driver => recognized_driver_path(relationship),
                        DescendantRelationship::Subsystem => {
                            recognized_subsystem_path(relationship)
                        }
                    }
            }
            DescendantKind::CharacterNode
            | DescendantKind::BlockNode
            | DescendantKind::SysfsObject => {
                descendant.relationship_kind == DescendantRelationship::Subsystem
                    && recognized_subsystem_path(relationship)
            }
        };
        let role_valid = match descendant.kind {
            DescendantKind::CharacterNode => {
                descendant.rdev.is_some()
                    && relationship.file_name().is_some_and(|name| {
                        matches!(name.to_str(), Some("tty" | "input" | "hidraw"))
                    })
            }
            DescendantKind::BlockNode => {
                descendant.rdev.is_some()
                    && relationship.file_name().is_some_and(|name| name == "block")
            }
            DescendantKind::SysfsObject => {
                descendant.rdev.is_none()
                    && relationship.file_name().is_some_and(|name| {
                        matches!(name.to_str(), Some("usb" | "usb-serial" | "net"))
                    })
            }
            DescendantKind::MembershipLink => descendant.rdev.is_none(),
        };
        descendant.object.device != root_device
            || descendant.object.inode == 0
            || !confined
            || !relationship_valid
            || !role_valid
            || descendant
                .target
                .is_none_or(|target| target.device != root_device || target.inode == 0)
    }) {
        return Err(unavailable("root snapshot descendant evidence is invalid"));
    }
    let mut relationship_identities = std::collections::BTreeMap::new();
    for descendant in &snapshot.descendant_objects {
        let identity = (descendant.relationship_kind, descendant.target.unwrap());
        if relationship_identities
            .insert(descendant.relationship.as_str(), identity)
            .is_some_and(|prior| prior != identity)
        {
            return Err(unavailable(
                "one sysfs relationship path has conflicting identities",
            ));
        }
    }

    let membership_link = |parent: &Path, kind: DescendantRelationship| {
        snapshot.descendant_objects.iter().find(|entry| {
            entry.kind == DescendantKind::MembershipLink
                && entry.relationship_kind == kind
                && Path::new(&entry.origin).parent() == Some(parent)
        })
    };
    for descendant in &snapshot.descendant_objects {
        if descendant.kind == DescendantKind::MembershipLink {
            let parent = Path::new(&descendant.origin)
                .parent()
                .ok_or_else(|| unavailable("membership link lacks a parent"))?;
            if parent != device_prefix
                && !snapshot.descendant_objects.iter().any(|object| {
                    object.kind != DescendantKind::MembershipLink
                        && Path::new(&object.origin) == parent
                })
            {
                return Err(unavailable("membership link has no retained parent object"));
            }
        } else {
            let origin = Path::new(&descendant.origin);
            let parent = origin
                .parent()
                .ok_or_else(|| unavailable("descendant object lacks a parent"))?;
            if parent != device_prefix
                && !snapshot.descendant_objects.iter().any(|object| {
                    object.kind != DescendantKind::MembershipLink
                        && Path::new(&object.origin) == parent
                })
            {
                return Err(unavailable(
                    "descendant object lacks an intermediate retained parent",
                ));
            }
            let subsystem = membership_link(origin, DescendantRelationship::Subsystem);
            if subsystem.is_none_or(|link| {
                link.relationship != descendant.relationship || link.target != descendant.target
            }) {
                return Err(unavailable(
                    "root snapshot descendant relationship graph is partial",
                ));
            }
            let driver_link = membership_link(origin, DescendantRelationship::Driver);
            if descendant.driver.as_deref()
                != driver_link.and_then(|link| {
                    Path::new(&link.relationship)
                        .file_name()
                        .and_then(|name| name.to_str())
                })
            {
                return Err(unavailable(
                    "descendant driver record and membership link disagree",
                ));
            }
        }
    }

    let root_subsystem = membership_link(&device_prefix, DescendantRelationship::Subsystem);
    if root_subsystem.is_none_or(|link| link.relationship != "bus/usb") {
        return Err(unavailable(
            "root USB device lacks USB subsystem membership",
        ));
    }
    let root_driver = membership_link(&device_prefix, DescendantRelationship::Driver);
    match snapshot.drivers.device_driver.as_deref() {
        Some(driver) => {
            let saved = saved_by_name.get(driver).copied();
            if root_driver.is_none_or(|link| {
                link.relationship != format!("bus/usb/drivers/{driver}") || link.target != saved
            }) {
                return Err(unavailable(
                    "root driver membership contradicts saved binding evidence",
                ));
            }
        }
        None if root_driver.is_some() => {
            return Err(unavailable("unbound root USB device retains a driver link"));
        }
        None => {}
    }

    for interface in snapshot
        .interfaces
        .iter()
        .filter(|interface| !interface.name.is_empty())
    {
        let origin = device_prefix.join(&interface.name);
        let objects: Vec<_> = snapshot
            .descendant_objects
            .iter()
            .filter(|descendant| {
                descendant.kind == DescendantKind::SysfsObject
                    && Path::new(&descendant.origin) == origin
            })
            .collect();
        let binding = snapshot
            .drivers
            .interfaces
            .iter()
            .find(|binding| binding.interface == interface.name)
            .ok_or_else(|| unavailable("current interface lacks binding evidence"))?;
        if objects.len() != 1
            || objects[0].relationship != "bus/usb"
            || objects[0].driver != binding.driver
            || interface.driver != binding.driver
        {
            return Err(unavailable(
                "current interface graph contradicts descriptor or binding evidence",
            ));
        }
        let driver_link = membership_link(&origin, DescendantRelationship::Driver);
        match binding.driver.as_deref() {
            Some(driver) => {
                let saved = saved_by_name.get(driver).copied();
                if driver_link.is_none_or(|link| {
                    link.relationship != format!("bus/usb/drivers/{driver}") || link.target != saved
                }) {
                    return Err(unavailable(
                        "current interface driver link contradicts saved binding evidence",
                    ));
                }
            }
            None if driver_link.is_some() => {
                return Err(unavailable(
                    "unbound current interface retains a driver link",
                ));
            }
            None => {}
        }
    }
    Ok(())
}

impl RootSnapshot {
    fn original_binding_names(&self) -> BTreeSet<(&str, Option<u8>, Option<&str>)> {
        self.drivers
            .interfaces
            .iter()
            .map(|value| {
                (
                    value.interface.as_str(),
                    value.class,
                    value.driver.as_deref(),
                )
            })
            .collect()
    }

    fn driver_binding_names(&self) -> BTreeSet<(&str, Option<u8>, Option<&str>)> {
        self.interfaces
            .iter()
            .filter(|value| !value.name.is_empty())
            .map(|value| {
                (
                    value.name.as_str(),
                    Some(value.class),
                    value.driver.as_deref(),
                )
            })
            .collect()
    }
}

fn valid_opaque_descriptors(
    descriptors: &[OpaqueDescriptorEvidence],
    owner: Option<(u8, u8)>,
) -> bool {
    descriptors.iter().all(|descriptor| {
        descriptor.length >= 2
            && usize::from(descriptor.length) == descriptor.bytes.len()
            && descriptor.bytes.first() == Some(&descriptor.length)
            && descriptor.bytes.get(1) == Some(&descriptor.descriptor_type)
            && descriptor.owning_interface == owner
    }) && descriptors
        .windows(2)
        .all(|pair| pair[0].position < pair[1].position)
}

fn unavailable(message: impl Into<String>) -> UsbError {
    UsbError::new(UsbErrorKind::Unavailable, message)
}

fn io_unavailable(message: &'static str, error: std::io::Error) -> UsbError {
    unavailable(format!("{message}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BootIdentityValue, SysfsRead};
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    fn uid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        sys: PathBuf,
        device: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let sys = temp.path().join("sys");
            let device = sys.join("devices/pci0000/usb1/1-2");
            fs::create_dir_all(sys.join("bus/usb/devices")).unwrap();
            fs::create_dir_all(sys.join("bus/usb/drivers/usb")).unwrap();
            fs::create_dir_all(sys.join("bus/usb/drivers/serial_driver")).unwrap();
            fs::create_dir_all(&device).unwrap();
            for directory in [
                &sys,
                &sys.join("bus"),
                &sys.join("bus/usb"),
                &sys.join("bus/usb/devices"),
                &sys.join("bus/usb/drivers"),
                &sys.join("bus/usb/drivers/usb"),
                &sys.join("bus/usb/drivers/serial_driver"),
                &sys.join("devices"),
                &sys.join("devices/pci0000"),
                &sys.join("devices/pci0000/usb1"),
                &device,
            ] {
                fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let attrs: &[(&str, &[u8])] = &[
                ("idVendor", b"1234\n"),
                ("idProduct", b"5678\n"),
                ("busnum", b"1\n"),
                ("devnum", b"2\n"),
                ("bDeviceClass", b"00\n"),
                ("bDeviceSubClass", b"00\n"),
                ("bDeviceProtocol", b"00\n"),
                ("bcdDevice", b"0100\n"),
                ("bNumConfigurations", b"1\n"),
                ("bConfigurationValue", b"1\n"),
                ("bNumInterfaces", b"1\n"),
                ("speed", b"480\n"),
            ];
            for (name, value) in attrs {
                let path = device.join(name);
                fs::write(&path, value).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            let descriptors = [
                18, 1, 0, 2, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 0, 0, 0, 1, 9, 2, 25, 0, 1,
                1, 0, 0x80, 50, 9, 4, 0, 0, 1, 0xff, 1, 2, 0, 7, 5, 0x81, 2, 64, 0, 0,
            ];
            fs::write(device.join("descriptors"), descriptors).unwrap();
            fs::set_permissions(
                device.join("descriptors"),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            symlink(sys.join("bus/usb"), device.join("subsystem")).unwrap();
            symlink(sys.join("bus/usb/drivers/usb"), device.join("driver")).unwrap();
            symlink(&device, sys.join("bus/usb/devices/1-2")).unwrap();
            let interface = device.join("1-2:1.0");
            fs::create_dir(&interface).unwrap();
            fs::set_permissions(&interface, fs::Permissions::from_mode(0o755)).unwrap();
            for (name, value) in [
                ("bInterfaceNumber", "00\n"),
                ("bInterfaceClass", "ff\n"),
                ("bInterfaceSubClass", "01\n"),
                ("bInterfaceProtocol", "02\n"),
                ("bAlternateSetting", "0\n"),
            ] {
                let path = interface.join(name);
                fs::write(&path, value).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            symlink(sys.join("bus/usb"), interface.join("subsystem")).unwrap();
            symlink(
                sys.join("bus/usb/drivers/serial_driver"),
                interface.join("driver"),
            )
            .unwrap();
            symlink(&interface, sys.join("bus/usb/devices/1-2:1.0")).unwrap();
            Self {
                _temp: temp,
                sys,
                device,
            }
        }

        fn reader(&self) -> PrivilegedSysfs {
            PrivilegedSysfs::for_test(&self.sys, uid(), BootIdentityValue::Known("boot-a".into()))
        }
    }

    #[test]
    fn directory_enumeration_fails_while_collecting_at_its_bound() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a"), b"").unwrap();
        fs::write(temp.path().join("b"), b"").unwrap();
        let directory = File::open(temp.path()).unwrap();
        assert!(directory_names(directory.as_raw_fd(), 1).is_err());
    }

    #[test]
    fn sysfs_mount_boundary_establishes_its_own_device_for_descendants() {
        let fixture = Fixture::new();
        let directory = File::open(&fixture.sys).unwrap();
        let mut sys = fstat(directory.as_raw_fd()).unwrap();
        sys.st_uid = uid();
        sys.st_mode = libc::S_IFDIR | 0o755;
        let mut slash = sys;
        slash.st_dev = sys.st_dev.saturating_add(1);
        assert_ne!(slash.st_dev, sys.st_dev);
        assert_eq!(
            validate_sysfs_mount_boundary(&slash, &sys, uid(), SYSFS_MAGIC_U64).unwrap(),
            sys.st_dev,
            "the production mount-boundary validator did not retain sys.st_dev"
        );
        let mut foreign_descendant = sys;
        foreign_descendant.st_dev = sys.st_dev.saturating_add(2);
        assert!(!acceptable_directory_metadata(
            &foreign_descendant,
            uid(),
            sys.st_dev,
            SYSFS_MAGIC_U64
        ));
    }

    #[test]
    fn checked_filesystem_authority_rejects_non_sysfs_facts() {
        let fixture = Fixture::new();
        let error = fixture
            .reader()
            .with_filesystem_type(0)
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::Unavailable);
    }

    #[test]
    fn stable_driver_target_requires_the_retained_root_device() {
        let fixture = Fixture::new();
        let directory = File::open(fixture.sys.join("bus/usb/drivers/usb")).unwrap();
        let before = fstat(directory.as_raw_fd()).unwrap();
        let after = fstat(directory.as_raw_fd()).unwrap();
        assert_eq!((before.st_dev, before.st_ino), (after.st_dev, after.st_ino));
        assert!(acceptable_directory_metadata(
            &after,
            uid(),
            before.st_dev,
            SYSFS_MAGIC_U64,
        ));
        assert!(
            !acceptable_directory_metadata(
                &after,
                uid(),
                before.st_dev.wrapping_add(1),
                SYSFS_MAGIC_U64,
            ),
            "stable driver target on a foreign st_dev was accepted"
        );
    }

    #[test]
    fn attribute_descriptors_require_sysfs_authority_and_root_device() {
        let fixture = Fixture::new();
        let directory = File::open(&fixture.device).unwrap();
        let root_device = fstat(directory.as_raw_fd()).unwrap().st_dev;
        assert!(
            read_attribute_with_authority_hooks(
                directory.as_raw_fd(),
                c"speed",
                uid(),
                root_device,
                0,
                None,
            )
            .is_err(),
            "non-sysfs attribute fact was accepted"
        );
        let different_device = |stat: &mut libc::stat| stat.st_dev = root_device.wrapping_add(1);
        assert!(
            read_attribute_with_authority_hooks(
                directory.as_raw_fd(),
                c"speed",
                uid(),
                root_device,
                SYSFS_MAGIC_U64,
                Some(&different_device),
            )
            .is_err(),
            "attribute from a different st_dev was accepted"
        );
    }

    #[test]
    fn privileged_pinning_never_enumerates_or_opens_other_inventory_rows() {
        let executable = std::env::current_exe().unwrap();
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        let name = format!("{module}::isolated_privileged_pinning_never_opens_fifo_data");
        let mut child = std::process::Command::new(executable)
            .arg("--ignored")
            .arg("--exact")
            .arg(&name)
            .arg("--nocapture")
            .env("ROBOTOU_FIFO_ORACLE_CHILD", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // SAFETY: pidfd_open observes only this fixture-owned child.
        let pidfd =
            unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as i32;
        assert!(pidfd >= 0, "cannot open FIFO oracle child pidfd");
        let mut pollfd = libc::pollfd {
            fd: pidfd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pollfd is valid; this is a failure-only watchdog, not a retry loop.
        let ready = unsafe { libc::poll(&mut pollfd, 1, 5_000) };
        // SAFETY: pidfd is owned by this test.
        unsafe { libc::close(pidfd) };
        if ready != 1 {
            let _ = child.kill();
            let _ = child.wait();
            panic!("FIFO oracle child blocked past the watchdog bound");
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("ROBOTOU_FIFO_ORACLE_OK"),
            "FIFO oracle child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    #[ignore]
    fn isolated_privileged_pinning_never_opens_fifo_data() {
        if std::env::var_os("ROBOTOU_FIFO_ORACLE_CHILD").is_none() {
            return;
        }
        let fixture = Fixture::new();
        let other = fixture.sys.join("devices/pci0000/usb1/1-3");
        fs::create_dir(&other).unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(fixture.sys.join("bus/usb"), other.join("subsystem")).unwrap();
        for (name, value) in [
            ("idProduct", b"5678\n".as_slice()),
            ("busnum", b"1\n"),
            ("devnum", b"3\n"),
            ("bDeviceClass", b"00\n"),
            ("bcdDevice", b"0100\n"),
            ("bNumConfigurations", b"1\n"),
        ] {
            fs::write(other.join(name), value).unwrap();
            fs::set_permissions(other.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        }
        let fifo_path = other.join("idVendor");
        let fifo = CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the path is fixture-local.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        symlink(&other, fixture.sys.join("bus/usb/devices/1-3")).unwrap();
        let effects = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let other_identity = fs::metadata(&other).unwrap();
        let requested_identity = fs::metadata(&fixture.device).unwrap();
        let hook_effects = effects.clone();
        let hook: FixtureHook = std::sync::Arc::new(move |point, name, directory| {
            let FixtureHookPoint::AttributeDataOpen { flags, stage } = point else {
                return;
            };
            let owner = if let Some(directory) = directory {
                assert_eq!(flags, ATTRIBUTE_FLAGS);
                assert_eq!(stage, AttributeOpenStage::AfterTypeCheck);
                let stat = fstat(directory).unwrap();
                if stat.st_dev == other_identity.dev() && stat.st_ino == other_identity.ino() {
                    "sibling"
                } else if stat.st_dev == requested_identity.dev()
                    && stat.st_ino == requested_identity.ino()
                {
                    "requested"
                } else {
                    "other"
                }
            } else {
                assert_eq!(flags, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW);
                assert_eq!(stage, AttributeOpenStage::BeforeTypeCheck);
                "inventory"
            };
            hook_effects.lock().unwrap().push((
                owner.to_owned(),
                name.to_bytes().to_vec(),
                ATTRIBUTE_FLAGS,
            ));
        });
        fixture
            .reader()
            .with_hook(hook.clone())
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        assert!(
            !effects
                .lock()
                .unwrap()
                .iter()
                .any(|(owner, name, _)| owner == "sibling" && name == b"idVendor"),
            "privileged pinning opened a sibling identity attribute"
        );

        let requested_vendor = fixture.device.join("idVendor");
        fs::remove_file(&requested_vendor).unwrap();
        let requested_fifo = CString::new(requested_vendor.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the pathname is confined to the fixture.
        assert_eq!(unsafe { libc::mkfifo(requested_fifo.as_ptr(), 0o600) }, 0);
        effects.lock().unwrap().clear();
        let result = fixture
            .reader()
            .with_hook(hook)
            .read_root_snapshot(&BusId::parse("1-2").unwrap());
        assert!(result.is_err(), "requested identity FIFO was accepted");
        assert!(
            !effects
                .lock()
                .unwrap()
                .iter()
                .any(|(owner, name, _)| owner == "requested" && name == b"idVendor"),
            "requested identity FIFO reached a data open"
        );

        assert!(
            !effects
                .lock()
                .unwrap()
                .iter()
                .any(|(owner, _, _)| owner == "inventory"),
            "privileged pinning routed through the production inventory reader"
        );
        println!("ROBOTOU_FIFO_ORACLE_OK");
    }

    #[test]
    fn same_pin_complete_snapshot() {
        let fixture = Fixture::new();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        assert_eq!(snapshot.configuration_value, 1);
        let inventory = LinuxSysfs::with_roots(
            fixture.sys.join("bus/usb/devices"),
            fixture.sys.join("devices"),
            &fixture.sys,
            BootIdentityValue::Known("boot-a".into()),
        );
        assert_eq!(
            inventory
                .pin_device(&BusId::parse("1-2").unwrap())
                .unwrap()
                .incarnation,
            snapshot.incarnation,
            "checked and inventory readers disagreed on physical identity"
        );
        assert_eq!(snapshot.interface_count, 1);
        assert_eq!(snapshot.speed, UsbSpeed::High);
        assert_eq!(snapshot.interfaces.len(), 1);
        assert_eq!(snapshot.interfaces[0].name, "1-2:1.0");
        assert_eq!(snapshot.interfaces[0].subclass, 1);
        assert_eq!(snapshot.interfaces[0].protocol, 2);
        assert_eq!(snapshot.interfaces[0].endpoints.len(), 1);
        assert_eq!(snapshot.drivers.device_driver.as_deref(), Some("usb"));
        assert_eq!(snapshot.saved_driver_targets.len(), 2);
        assert!(snapshot
            .saved_driver_targets
            .iter()
            .all(|target| target.object.device != 0 && target.object.inode != 0));
        assert!(!snapshot.descendant_objects.is_empty());
    }

    #[test]
    fn multidigit_interface_capture_serialization_round_trips_in_numeric_order() {
        let fixture = Fixture::new();
        fs::write(fixture.device.join("bNumInterfaces"), b"11\n").unwrap();
        fs::write(fixture.device.join("1-2:1.0/bInterfaceSubClass"), b"00\n").unwrap();
        fs::write(fixture.device.join("1-2:1.0/bInterfaceProtocol"), b"00\n").unwrap();
        let mut descriptors = vec![
            18, 1, 0, 2, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 0, 0, 0, 1, 9, 2, 108, 0, 11,
            1, 0, 0x80, 50,
        ];
        for number in 0_u8..=10 {
            descriptors.extend([9, 4, number, 0, 0, 0xff, 0, 0, 0]);
            if number == 0 {
                continue;
            }
            let name = format!("1-2:1.{number}");
            let interface = fixture.device.join(&name);
            fs::create_dir(&interface).unwrap();
            fs::set_permissions(&interface, fs::Permissions::from_mode(0o755)).unwrap();
            for (attribute, value) in [
                ("bInterfaceNumber", format!("{number:02x}\n")),
                ("bInterfaceClass", "ff\n".into()),
                ("bInterfaceSubClass", "00\n".into()),
                ("bInterfaceProtocol", "00\n".into()),
                ("bAlternateSetting", "0\n".into()),
            ] {
                let path = interface.join(attribute);
                fs::write(&path, value).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            symlink(fixture.sys.join("bus/usb"), interface.join("subsystem")).unwrap();
            symlink(
                fixture.sys.join("bus/usb/drivers/serial_driver"),
                interface.join("driver"),
            )
            .unwrap();
            symlink(&interface, fixture.sys.join("bus/usb/devices").join(name)).unwrap();
        }
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        let encoded = serde_json::to_vec(&snapshot).unwrap();
        let decoded = serde_json::from_slice::<RootSnapshot>(&encoded);
        assert!(
            decoded.is_ok(),
            "a captured snapshot became unreadable after canonical serialization: {decoded:?}"
        );
        let decoded = decoded.unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(
            decoded
                .interfaces
                .iter()
                .filter(|interface| !interface.name.is_empty())
                .map(|interface| interface.number)
                .collect::<Vec<_>>(),
            (0_u8..=10).collect::<Vec<_>>()
        );
    }

    #[test]
    fn same_pin_lookup_swap_is_refused() {
        let fixture = Fixture::new();
        let reader = fixture.reader();
        let busid = BusId::parse("1-2").unwrap();
        let pin = reader.sysfs.pin_device(&busid).unwrap();
        let replacement = fixture.sys.join("devices/pci0000/usb1/1-9");
        fs::create_dir(&replacement).unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_file(fixture.sys.join("bus/usb/devices/1-2")).unwrap();
        symlink(&replacement, fixture.sys.join("bus/usb/devices/1-2")).unwrap();
        assert_eq!(
            reader.read_pinned_root_snapshot(&pin).unwrap_err().kind,
            UsbErrorKind::IncarnationChanged
        );
    }

    #[test]
    fn platform_unreachable_mutation() {
        fn rust_sources(root: &Path, result: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(root).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_sources(&path, result);
                } else if path.extension().is_some_and(|value| value == "rs") {
                    result.push(path);
                }
            }
        }
        fn forbidden_reference(crates: &Path, path: &Path, source: &str) -> bool {
            let relative = path.strip_prefix(crates).unwrap();
            if relative.starts_with("robotou/src") {
                return source.contains("PrivilegedSysfs");
            }
            if relative != Path::new("robotou-usb/src/linux/safety.rs") {
                return source.contains("PrivilegedSysfs {")
                    || source.contains("PrivilegedSysfs::")
                    || source.contains("type PrivilegedAlias")
                    || source.contains("struct PrivilegedWrapper");
            }
            source.contains("fn production")
                || source.contains("fn make_privileged")
                || source.contains("type PrivilegedAlias")
                || source.contains("struct PrivilegedWrapper")
                || source.contains("Self { seal:")
        }

        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut sources = Vec::new();
        rust_sources(&crates.join("robotou-usb/src"), &mut sources);
        rust_sources(&crates.join("robotou/src"), &mut sources);
        for path in sources {
            let source = fs::read_to_string(&path).unwrap();
            let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
            assert!(
                !forbidden_reference(crates, &path, production),
                "privileged evidence reader became reachable in {}",
                path.display()
            );
        }
        // Actions checks out the repository under a directory named like the app.
        let checkout = Path::new("work/robotou/robotou/crates");
        let safety = checkout.join("robotou-usb/src/linux/safety.rs");
        let usb = checkout.join("robotou-usb/src/linux/mod.rs");
        let app = checkout.join("robotou/src/secondary.rs");
        assert!(!forbidden_reference(
            checkout,
            &safety,
            "pub struct PrivilegedSysfs {}"
        ));
        assert!(!forbidden_reference(
            checkout,
            &usb,
            "pub use safety::PrivilegedSysfs;"
        ));
        for (path, source) in [
            (&safety, "fn make() -> PrivilegedSysfs { Self { seal: unsafe { unreachable_unchecked() } } }"),
            (&usb, "PrivilegedSysfs::new()"),
            (&usb, "type PrivilegedAlias = PrivilegedSysfs;"),
            (&usb, "struct PrivilegedWrapper(PrivilegedSysfs);"),
            (&safety, "fn make_privileged() {}"),
            (&app, "use robotou_usb::PrivilegedSysfs;"),
        ] {
            assert!(
                forbidden_reference(checkout, path, source),
                "negative source fixture escaped scan: {}",
                path.display()
            );
        }
        let safety_production = include_str!("safety.rs")
            .split("#[cfg(test)]\nmod tests")
            .next()
            .unwrap();
        assert!(safety_production.contains("enum Seal {}"));
        assert!(safety_production.contains("match value.seal {}"));
        assert!(!safety_production.contains("sysfs.pin_device("));
    }

    #[test]
    fn privileged_snapshot_rechecks_full_incarnation() {
        for (attribute, value) in [
            ("idVendor", "1235\n"),
            ("idProduct", "5679\n"),
            ("bcdDevice", "0101\n"),
            ("bDeviceClass", "01\n"),
            ("bNumConfigurations", "2\n"),
            ("busnum", "2\n"),
            ("devnum", "3\n"),
        ] {
            let fixture = Fixture::new();
            let reader = fixture.reader();
            let busid = BusId::parse("1-2").unwrap();
            let pin = reader.sysfs.pin_device(&busid).unwrap();
            fs::write(fixture.device.join(attribute), value).unwrap();
            assert_eq!(
                reader.read_pinned_root_snapshot(&pin).unwrap_err().kind,
                UsbErrorKind::IncarnationChanged,
                "incarnation field {attribute} was not rechecked"
            );
        }
        let fixture = Fixture::new();
        let reader = fixture.reader();
        let busid = BusId::parse("1-2").unwrap();
        let pin = reader.sysfs.pin_device(&busid).unwrap();
        fs::write(fixture.device.join("serial"), b"new-serial\n").unwrap();
        fs::set_permissions(
            fixture.device.join("serial"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert_eq!(
            reader.read_pinned_root_snapshot(&pin).unwrap_err().kind,
            UsbErrorKind::IncarnationChanged
        );
    }

    #[test]
    fn status_and_match_parsers() {
        assert_eq!(
            parse_usbip_status(b" \t1\n").unwrap(),
            UsbipStatus::Available
        );
        assert_eq!(parse_usbip_status(b"2").unwrap(), UsbipStatus::Used);
        assert_eq!(parse_usbip_status(b"3\n").unwrap(), UsbipStatus::Error);
        for invalid in [b"0".as_slice(), b"4", b"+1", b"1 2", "\u{a0}1".as_bytes()] {
            assert!(parse_usbip_status(invalid).is_err(), "accepted {invalid:?}");
        }
        let mut oversized_valid = vec![b' '; ATTRIBUTE_LIMIT + 1];
        oversized_valid[ATTRIBUTE_LIMIT / 2] = b'1';
        assert!(parse_usbip_status(&oversized_valid).is_err());
        let parsed = parse_match_busid(b"1-2\t2-3.4\n").unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parse_match_busid(b"1-2 1-2").is_err());
        assert!(parse_match_busid(b"not-a-busid").is_err());
        assert!(parse_match_busid(&vec![b'x'; MATCH_LIMIT + 1]).is_err());
        assert!(parse_match_busid(b"").unwrap().is_empty());
    }

    #[test]
    fn privileged_numeric_parsers_are_ascii_only_and_full_token() {
        assert_eq!(parse_fixed_hex_u8(b" ff\n").unwrap(), 0xff);
        assert_eq!(parse_decimal_u8(b"255\n", false).unwrap(), 255);
        assert_eq!(parse_decimal_u16(b"65535\n").unwrap(), 65535);
        for (token, speed) in [
            (b"1.5".as_slice(), UsbSpeed::Low),
            (b"12", UsbSpeed::Full),
            (b"480", UsbSpeed::High),
            (b"5000", UsbSpeed::Super),
            (b"10000", UsbSpeed::SuperPlus),
            (b"20000", UsbSpeed::SuperPlus),
        ] {
            assert_eq!(parse_speed(token).unwrap(), speed);
        }
        for invalid in [b"f".as_slice(), b"fff", b"+1", b"1 2", "\u{a0}1".as_bytes()] {
            assert!(parse_fixed_hex_u8(invalid).is_err());
        }
        for invalid in [b"-1".as_slice(), b"256", b"1 2", "\u{a0}1".as_bytes()] {
            assert!(parse_decimal_u8(invalid, false).is_err());
        }
    }

    #[test]
    fn checked_attribute_open_rejects_special_links_modes_and_owner() {
        let fixture = Fixture::new();
        let path = fixture.device.join("speed");
        fs::remove_file(&path).unwrap();
        symlink(fixture.device.join("idVendor"), &path).unwrap();
        assert_eq!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .unwrap_err()
                .kind,
            UsbErrorKind::Unavailable
        );

        let fixture = Fixture::new();
        fs::set_permissions(
            fixture.device.join("speed"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());

        let fixture = Fixture::new();
        assert!(PrivilegedSysfs::for_test(
            &fixture.sys,
            uid().wrapping_add(1),
            BootIdentityValue::Known("boot-a".into()),
        )
        .read_root_snapshot(&BusId::parse("1-2").unwrap())
        .is_err());
    }

    #[test]
    fn attribute_owner_discriminator_runs_before_data_open() {
        let fixture = Fixture::new();
        let directory = File::open(&fixture.device).unwrap();
        let opened = std::sync::atomic::AtomicBool::new(false);
        let wrong_owner = |stat: &mut libc::stat| stat.st_uid = uid().wrapping_add(1);
        let mark_open = || opened.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(read_attribute_with_hooks(
            directory.as_raw_fd(),
            c"speed",
            uid(),
            ATTRIBUTE_LIMIT,
            Some(&wrong_owner),
            Some(&mark_open),
        )
        .is_err());
        assert!(
            !opened.load(std::sync::atomic::Ordering::SeqCst),
            "wrong-owner attribute reached data open"
        );
    }

    #[test]
    fn data_open_before_type_check_is_logged_and_refused() {
        if std::env::var_os("ROBOTOU_PRECHECK_FIFO_CHILD").is_none() {
            let executable = std::env::current_exe().unwrap();
            let module = module_path!();
            let module = module.split_once("::").map_or(module, |(_, rest)| rest);
            let name = format!("{module}::data_open_before_type_check_is_logged_and_refused");
            let mut child = std::process::Command::new(executable)
                .arg("--exact")
                .arg(&name)
                .arg("--nocapture")
                .env("ROBOTOU_PRECHECK_FIFO_CHILD", "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            // SAFETY: pidfd_open observes only this fixture-owned child.
            let pidfd =
                unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as i32;
            assert!(pidfd >= 0, "cannot open pre-check FIFO child pidfd");
            let mut pollfd = libc::pollfd {
                fd: pidfd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: this is a failure-only watchdog around a deliberately hazardous open.
            let ready = unsafe { libc::poll(&mut pollfd, 1, 5_000) };
            // SAFETY: pidfd is owned by this test.
            unsafe { libc::close(pidfd) };
            if ready != 1 {
                let _ = child.kill();
                let _ = child.wait();
                panic!("pre-check FIFO child blocked past the watchdog bound");
            }
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "pre-check FIFO child failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        let fixture = Fixture::new();
        let path = fixture.device.join("speed");
        fs::remove_file(&path).unwrap();
        let fifo = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the pathname is fixture-local.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let directory = File::open(&fixture.device).unwrap();
        let root_device = fstat(directory.as_raw_fd()).unwrap().st_dev;
        let events = std::sync::Mutex::new(Vec::new());
        let record = |flags, stage, _| events.lock().unwrap().push((flags, stage));
        let result = read_attribute_inner(
            directory.as_raw_fd(),
            c"speed",
            AttributeAuthority {
                expected_uid: uid(),
                expected_filesystem_type: Some(SYSFS_MAGIC_U64),
                root_device,
                observed_filesystem_type: Some(SYSFS_MAGIC_U64),
            },
            ATTRIBUTE_LIMIT,
            AttributeReadHooks {
                metadata: None,
                opened_metadata: None,
                preopen: None,
                open_effect: Some(&record),
                open_stage: AttributeOpenStage::BeforeTypeCheck,
            },
        );
        assert!(
            result.is_err(),
            "FIFO opened before its type check was accepted"
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![(ATTRIBUTE_FLAGS, AttributeOpenStage::BeforeTypeCheck)],
            "the actual pre-check open did not emit its flags and stage"
        );
    }

    #[test]
    fn opened_attribute_revalidates_same_inode_permissions() {
        let fixture = Fixture::new();
        let directory = File::open(&fixture.device).unwrap();
        let speed = fixture.device.join("speed");
        let change_mode = || {
            fs::set_permissions(&speed, fs::Permissions::from_mode(0o666)).unwrap();
        };
        assert!(
            read_attribute_with_hooks(
                directory.as_raw_fd(),
                c"speed",
                uid(),
                ATTRIBUTE_LIMIT,
                None,
                Some(&change_mode),
            )
            .is_err(),
            "same-inode writable mode change was accepted"
        );
    }

    #[test]
    fn checked_attribute_open_rejects_fifo_hardlink_directory_and_open_swap() {
        let fixture = Fixture::new();
        let speed = fixture.device.join("speed");
        fs::remove_file(&speed).unwrap();
        let fifo = CString::new(speed.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the path is a fixture-local NUL-terminated pathname.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let directory = File::open(&fixture.device).unwrap();
        let opened = std::sync::atomic::AtomicBool::new(false);
        let mark_open = || opened.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(read_attribute_with_hooks(
            directory.as_raw_fd(),
            c"speed",
            uid(),
            ATTRIBUTE_LIMIT,
            None,
            Some(&mark_open),
        )
        .is_err());
        assert!(
            !opened.load(std::sync::atomic::Ordering::SeqCst),
            "FIFO reached data-capable open"
        );

        let fixture = Fixture::new();
        fs::hard_link(
            fixture.device.join("speed"),
            fixture.device.join("speed-copy"),
        )
        .unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());

        let fixture = Fixture::new();
        fs::remove_file(fixture.device.join("speed")).unwrap();
        fs::create_dir(fixture.device.join("speed")).unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());

        let fixture = Fixture::new();
        let directory = File::open(&fixture.device).unwrap();
        let victim = fixture.device.join("bConfigurationValue");
        let replacement = fixture.device.join("replacement-attribute");
        fs::write(&replacement, b"1\n").unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o644)).unwrap();
        let swap = || fs::rename(&replacement, &victim).unwrap();
        assert!(
            read_attribute_with_hooks(
                directory.as_raw_fd(),
                c"bConfigurationValue",
                uid(),
                ATTRIBUTE_LIMIT,
                None,
                Some(&swap),
            )
            .is_err(),
            "attribute inode replacement was accepted"
        );

        let fixture = Fixture::new();
        let victim = fixture.device.join("bConfigurationValue");
        let victim_for_hook = victim.clone();
        let hook: FixtureHook = std::sync::Arc::new(move |point, _, _| {
            if point == FixtureHookPoint::ClosingObservation {
                fs::set_permissions(&victim_for_hook, fs::Permissions::from_mode(0o666)).unwrap();
            }
        });
        assert!(fixture
            .reader()
            .with_hook(hook)
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());
    }

    #[test]
    fn checked_attribute_open_uses_all_required_flags() {
        let fixture = Fixture::new();
        let observations = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hook_observations = observations.clone();
        let hook: FixtureHook = std::sync::Arc::new(move |point, _, fd| {
            if let FixtureHookPoint::AttributeDataOpen {
                flags,
                stage: AttributeOpenStage::AfterTypeCheck,
            } = point
            {
                let fd = fd.unwrap();
                // SAFETY: the hook receives the live descriptor owned by the checked reader.
                let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                // SAFETY: the hook receives the live descriptor owned by the checked reader.
                let descriptor = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                hook_observations
                    .lock()
                    .unwrap()
                    .push((flags, status, descriptor));
            }
        });
        fixture
            .reader()
            .with_hook(hook)
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        let observations = observations.lock().unwrap();
        assert!(!observations.is_empty());
        for (arguments, status, descriptor) in observations.iter().copied() {
            let required_arguments = libc::O_RDONLY
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK
                | libc::O_NOCTTY;
            assert_eq!(arguments & required_arguments, required_arguments);
            assert_eq!(status & libc::O_NONBLOCK, libc::O_NONBLOCK);
            assert_eq!(descriptor & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
    }

    #[test]
    fn interface_membership_is_strict_unique_and_exact() {
        let fixture = Fixture::new();
        fs::write(fixture.device.join("bNumInterfaces"), b"2\n").unwrap();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[22] = 2;
        descriptors[20] += 9;
        descriptors.extend_from_slice(&[9, 4, 1, 0, 0, 0xff, 1, 2, 0]);
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        let duplicate = fixture.device.join("1-2:1.1");
        fs::create_dir(&duplicate).unwrap();
        fs::set_permissions(&duplicate, fs::Permissions::from_mode(0o755)).unwrap();
        for (name, value) in [
            ("bInterfaceNumber", "00\n"),
            ("bInterfaceClass", "ff\n"),
            ("bInterfaceSubClass", "01\n"),
            ("bInterfaceProtocol", "02\n"),
            ("bAlternateSetting", "0\n"),
        ] {
            fs::write(duplicate.join(name), value).unwrap();
            fs::set_permissions(duplicate.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        }
        symlink(fixture.sys.join("bus/usb"), duplicate.join("subsystem")).unwrap();
        symlink(
            fixture.sys.join("bus/usb/drivers/serial_driver"),
            duplicate.join("driver"),
        )
        .unwrap();
        symlink(&duplicate, fixture.sys.join("bus/usb/devices/1-2:1.1")).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "duplicate interface number was accepted"
        );
    }

    #[test]
    fn descendant_relationship_targets_and_node_roles_are_complete() {
        let fixture = Fixture::new();
        let descendant = fixture.device.join("ghost-tty");
        fs::create_dir(&descendant).unwrap();
        fs::set_permissions(&descendant, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(descendant.join("dev"), b"188:0\n").unwrap();
        fs::set_permissions(descendant.join("dev"), fs::Permissions::from_mode(0o644)).unwrap();
        symlink(fixture.sys.join("bus/tty"), descendant.join("subsystem")).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "recognized but nonexistent subsystem target was accepted"
        );

        let fixture = Fixture::new();
        fs::create_dir_all(fixture.sys.join("bus/tty")).unwrap();
        fs::set_permissions(
            fixture.sys.join("bus/tty"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let descendant = fixture.device.join("ttyACM0");
        fs::create_dir(&descendant).unwrap();
        fs::set_permissions(&descendant, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(fixture.sys.join("bus/tty"), descendant.join("subsystem")).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "tty descendant without dev was accepted as a non-node"
        );
    }

    #[test]
    fn closing_observation_detects_driver_target_replacement_with_unchanged_link() {
        let fixture = Fixture::new();
        let target = fixture.sys.join("bus/usb/drivers/serial_driver");
        let old = fixture.sys.join("bus/usb/drivers/serial_driver-old");
        let hook: FixtureHook = std::sync::Arc::new(move |point, _, _| {
            if point == FixtureHookPoint::ClosingObservation {
                fs::rename(&target, &old).unwrap();
                fs::create_dir(&target).unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
            }
        });
        assert!(
            fixture
                .reader()
                .with_hook(hook)
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "driver target replacement behind an unchanged link was accepted"
        );
    }

    #[test]
    fn unreadable_descendant_device_number_refuses_completeness() {
        let fixture = Fixture::new();
        let dev = fixture.device.join("1-2:1.0/dev");
        fs::write(&dev, b"188:0\n").unwrap();
        fs::set_permissions(&dev, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());
    }

    #[test]
    fn closing_observation_rejects_interface_and_driver_changes() {
        let fixture = Fixture::new();
        let driver = fixture.device.join("1-2:1.0/driver");
        let replacement = fixture.sys.join("bus/usb/drivers/usb");
        let hook: FixtureHook = std::sync::Arc::new(move |point, _, _| {
            if point == FixtureHookPoint::ClosingObservation {
                fs::remove_file(&driver).unwrap();
                symlink(&replacement, &driver).unwrap();
            }
        });
        assert!(fixture
            .reader()
            .with_hook(hook)
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());
    }

    #[test]
    fn descendant_replacement_between_stat_and_open_is_refused() {
        let fixture = Fixture::new();
        let interface = fixture.device.join("1-2:1.0");
        let staging = fixture.sys.join("staging");
        fs::create_dir(&staging).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755)).unwrap();
        let replacement = staging.join("replacement-interface");
        let retired = fixture.sys.join("retired-interface");
        fs::create_dir(&replacement).unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
        for (name, value) in [
            ("bInterfaceNumber", "00\n"),
            ("bInterfaceClass", "ff\n"),
            ("bInterfaceSubClass", "01\n"),
            ("bInterfaceProtocol", "02\n"),
            ("bAlternateSetting", "0\n"),
        ] {
            fs::write(replacement.join(name), value).unwrap();
            fs::set_permissions(replacement.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        }
        symlink(fixture.sys.join("bus/usb"), replacement.join("subsystem")).unwrap();
        symlink(
            fixture.sys.join("bus/usb/drivers/serial_driver"),
            replacement.join("driver"),
        )
        .unwrap();
        let fired = std::sync::atomic::AtomicBool::new(false);
        let hook: FixtureHook = std::sync::Arc::new(move |point, name, _| {
            if point == FixtureHookPoint::DescendantOpen
                && name.to_bytes() == b"1-2:1.0"
                && !fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                fs::rename(&interface, &retired).unwrap();
                fs::rename(&replacement, &interface).unwrap();
            }
        });
        let error = fixture
            .reader()
            .with_hook(hook)
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::Unavailable);
    }

    #[test]
    fn current_nonzero_alternate_and_all_unbound_snapshots_are_complete() {
        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[20] += 9;
        descriptors[30] = 1;
        descriptors.splice(27..27, [9, 4, 0, 0, 0, 0xff, 1, 2, 0]);
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        fs::write(fixture.device.join("1-2:1.0/bAlternateSetting"), b"1\n").unwrap();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        assert_eq!(snapshot.interfaces.len(), 2);
        assert_eq!(
            snapshot
                .interfaces
                .iter()
                .filter(|value| !value.name.is_empty())
                .count(),
            1
        );
        assert_eq!(
            snapshot
                .interfaces
                .iter()
                .find(|value| !value.name.is_empty())
                .unwrap()
                .alternate_setting,
            1
        );
        fs::write(fixture.device.join("1-2:1.0/bAlternateSetting"), b"2\n").unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "an absent current alternate was accepted"
        );

        let fixture = Fixture::new();
        fs::remove_file(fixture.device.join("driver")).unwrap();
        fs::remove_file(fixture.device.join("1-2:1.0/driver")).unwrap();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        assert!(snapshot.saved_driver_targets.is_empty());

        let mut incomplete = snapshot;
        incomplete.saved_driver_targets.push(SavedDriverTarget {
            driver: "invented".into(),
            object: KernelObjectIdentity {
                device: 1,
                inode: 2,
            },
        });
        assert!(validate_root_snapshot(&incomplete).is_err());
    }

    #[test]
    fn whole_descriptor_stream_and_bounded_opaque_evidence_are_validated() {
        let fixture = Fixture::new();
        fs::write(fixture.device.join("bNumConfigurations"), b"2\n").unwrap();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[17] = 2;
        descriptors
            .extend_from_slice(&[9, 2, 18, 0, 1, 2, 0, 0x80, 50, 9, 4, 0, 0, 0, 0xff, 0, 0, 0]);
        fs::write(fixture.device.join("descriptors"), &descriptors).unwrap();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        assert_eq!(snapshot.configurations.len(), 2);
        assert_eq!(snapshot.configurations[1].interfaces.len(), 1);

        let inactive_interface_offset = descriptors.len() - 9;
        descriptors[inactive_interface_offset + 4] = 1;
        fs::write(fixture.device.join("descriptors"), &descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "incomplete inactive configuration member was accepted"
        );
        descriptors[inactive_interface_offset + 4] = 0;

        descriptors.truncate(descriptors.len() - 9);
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "malformed inactive configuration was accepted"
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[5] = 1;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "device subclass conflict was accepted"
        );

        for (position, inserted, label) in [
            (
                27,
                vec![8, 11, 1, 1, 2, 2, 1, 0],
                "IAD range outside configuration",
            ),
            (
                36,
                vec![8, 11, 0, 1, 2, 2, 1, 0],
                "IAD after its first interface",
            ),
            (
                27,
                vec![8, 11, 0, 1, 2, 2, 1, 0, 8, 11, 0, 1, 2, 2, 1, 0],
                "overlapping IAD ranges",
            ),
            (
                36,
                vec![5, 0x24, 0, 0x10, 1, 5, 0x24, 0, 0x10, 1],
                "duplicate CDC Header",
            ),
            (
                36,
                vec![5, 0x24, 1, 0, 9],
                "missing Call Management data interface",
            ),
            (36, vec![5, 0x24, 6, 1, 0], "Union master mismatch"),
        ] {
            let fixture = Fixture::new();
            let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
            if inserted.get(1) == Some(&0x24) {
                descriptors[32] = 0x02;
                fs::write(fixture.device.join("1-2:1.0/bInterfaceClass"), b"02\n").unwrap();
                fs::write(fixture.device.join("descriptors"), &descriptors).unwrap();
                fixture
                    .reader()
                    .read_root_snapshot(&BusId::parse("1-2").unwrap())
                    .unwrap_or_else(|error| panic!("clean CDC baseline failed: {error}"));
            }
            descriptors.splice(position..position, inserted.clone());
            descriptors[20] += inserted.len() as u8;
            fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
            assert!(
                fixture
                    .reader()
                    .read_root_snapshot(&BusId::parse("1-2").unwrap())
                    .is_err(),
                "{label} was accepted"
            );
        }

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors.splice(36..36, [4, 0x21, 0xaa, 0x55]);
        descriptors[20] += 4;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        let opaque = &snapshot.interfaces[0].opaque_descriptors[0];
        assert_eq!((opaque.descriptor_type, opaque.length), (0x21, 4));
        assert_eq!(opaque.bytes, [4, 0x21, 0xaa, 0x55]);

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[39] = 0xc2;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .expect("kernel-tolerated endpoint attributes were refused");
        assert_eq!(
            snapshot.interfaces[0].endpoints[0].deviations,
            [
                EndpointDeviation::PacketSizeOutOfRange,
                EndpointDeviation::AttributesReserved,
            ]
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[41] = 0x08;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .expect("inapplicable transaction bits were refused");
        assert_eq!(
            snapshot.interfaces[0].endpoints[0].deviations,
            [
                EndpointDeviation::PacketSizeOutOfRange,
                EndpointDeviation::MultiplierAtWrongTransfer,
            ]
        );

        let fixture = Fixture::new();
        fs::write(fixture.device.join("speed"), b"5000\n").unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "SuperSpeed endpoint without a companion was accepted"
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors.extend_from_slice(&[6, 0x30, 0, 0, 0, 0]);
        descriptors[20] += 6;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "High-Speed endpoint companion was accepted"
        );
    }

    #[test]
    fn complete_snapshot_rejects_malformed_or_conflicting_descriptors() {
        let fixture = Fixture::new();
        fs::write(fixture.device.join("descriptors"), [1_u8, 4]).unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());

        let fixture = Fixture::new();
        fs::write(fixture.device.join("bNumInterfaces"), "2\n").unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[31] = 2;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());

        let fixture = Fixture::new();
        let descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        fs::write(fixture.device.join("descriptors"), &descriptors[18..]).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "missing device descriptor was accepted"
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[20] = 18;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "short wTotalLength was accepted"
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[22] = 2;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "configuration interface-count mismatch was accepted"
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[32] = 0x02;
        fs::write(fixture.device.join("1-2:1.0/bInterfaceClass"), b"02\n").unwrap();
        fs::write(fixture.device.join("descriptors"), &descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_ok(),
            "clean Communications baseline was invalid"
        );
        descriptors.splice(36..36, [4, 0x24, 0x06, 0]);
        descriptors[20] += 4;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "truncated CDC descriptor was accepted"
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[32] = 0x02;
        fs::write(fixture.device.join("1-2:1.0/bInterfaceClass"), b"02\n").unwrap();
        fs::write(fixture.device.join("descriptors"), &descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_ok(),
            "clean Communications baseline was invalid"
        );
        descriptors.splice(36..36, [5, 0x24, 0x00, 0x10, 0x01, 5, 0x24, 0x06, 0, 1]);
        descriptors[20] += 10;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "CDC Union naming an absent interface was accepted"
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[31] = 2;
        descriptors.extend_from_slice(&[7, 5, 0x81, 2, 64, 0, 0]);
        descriptors[20] += 7;
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "duplicate endpoint was accepted"
        );
    }

    #[test]
    fn duplicate_cdc_functional_descriptors_are_independently_refused() {
        let cases: &[(&str, &[u8])] = &[
            ("Call Management", &[5, 0x24, 1, 0, 0, 5, 0x24, 1, 0, 0]),
            ("ACM", &[4, 0x24, 2, 0, 4, 0x24, 2, 0]),
            (
                "Ethernet",
                &[
                    13, 0x24, 15, 1, 0, 0, 0, 0, 0xdc, 0x05, 0, 0, 0, 13, 0x24, 15, 1, 0, 0, 0, 0,
                    0xdc, 0x05, 0, 0, 0,
                ],
            ),
        ];
        for (label, inserted) in cases {
            let fixture = Fixture::new();
            let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
            descriptors[32] = 0x02;
            fs::write(fixture.device.join("1-2:1.0/bInterfaceClass"), b"02\n").unwrap();
            fs::write(fixture.device.join("descriptors"), &descriptors).unwrap();
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .unwrap_or_else(|error| panic!("clean {label} baseline failed: {error}"));
            descriptors.splice(36..36, inserted.iter().copied());
            descriptors[20] += inserted.len() as u8;
            fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
            assert!(
                fixture
                    .reader()
                    .read_root_snapshot(&BusId::parse("1-2").unwrap())
                    .is_err(),
                "duplicate CDC {label} descriptors were accepted"
            );
        }
    }

    #[test]
    fn unknown_boot_or_unreadable_serial_differs_from_known_serial_absence() {
        let error_fixture = Fixture::new();
        let error_reader = error_fixture.reader();
        let roots = CheckedRoots::open(&error_reader).unwrap();
        assert!(
            read_optional_attribute(-1, c"serial", &roots, 32).is_err(),
            "non-ENOENT optional-attribute error was treated as absence"
        );
        let fixture = Fixture::new();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_ok());

        let fixture = Fixture::new();
        fs::write(fixture.device.join("serial"), b"serial\n").unwrap();
        fs::set_permissions(
            fixture.device.join("serial"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());

        let fixture = Fixture::new();
        fs::write(fixture.device.join("serial"), vec![b'a'; 256]).unwrap();
        fs::set_permissions(
            fixture.device.join("serial"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let result = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap());
        assert!(
            result.is_ok(),
            "maximum-size serial was refused: {result:?}"
        );

        let fixture = Fixture::new();
        fs::write(fixture.device.join("serial"), vec![b'a'; 257]).unwrap();
        fs::set_permissions(
            fixture.device.join("serial"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "oversized serial was truncated or accepted"
        );

        let fixture = Fixture::new();
        let reader = PrivilegedSysfs::for_test(&fixture.sys, uid(), BootIdentityValue::Uncertain);
        assert!(reader
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());
    }

    #[test]
    fn endpoint_layout_table_records_linux_fixups_and_rejects_ambiguity() {
        let baseline = EndpointEvidence {
            address: 0x81,
            attributes: 2,
            max_packet_size: 64,
            interval: 0,
            descriptor_length: 7,
            audio_extension: Vec::new(),
            companion: None,
            deviations: Vec::new(),
        };
        assert_eq!(
            endpoint_deviations(UsbSpeed::Full, &baseline).unwrap(),
            vec![]
        );

        let cases = [
            (
                UsbSpeed::Low,
                EndpointEvidence {
                    attributes: 2,
                    ..baseline.clone()
                },
                vec![EndpointDeviation::PacketSizeOutOfRange],
            ),
            (
                UsbSpeed::Full,
                EndpointEvidence {
                    attributes: 3,
                    max_packet_size: 64 | (1 << 11),
                    interval: 1,
                    ..baseline.clone()
                },
                vec![EndpointDeviation::MultiplierAtWrongSpeed],
            ),
            (
                UsbSpeed::High,
                EndpointEvidence {
                    attributes: 0x31,
                    max_packet_size: 1024,
                    interval: 1,
                    ..baseline.clone()
                },
                vec![EndpointDeviation::IsochronousUsageReserved],
            ),
            (
                UsbSpeed::High,
                EndpointEvidence {
                    attributes: 3,
                    max_packet_size: 1024,
                    interval: 0,
                    ..baseline.clone()
                },
                vec![EndpointDeviation::IntervalOutOfRange],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    max_packet_size: 1024,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 16,
                        attributes: 0,
                        bytes_per_interval: 0,
                    }),
                    ..baseline.clone()
                },
                vec![EndpointDeviation::CompanionMaxBurstOutOfRange],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    max_packet_size: 1024,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 0,
                        attributes: 17,
                        bytes_per_interval: 0,
                    }),
                    ..baseline.clone()
                },
                vec![EndpointDeviation::CompanionStreamsOutOfRange],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    attributes: 1,
                    max_packet_size: 1024,
                    interval: 1,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 0,
                        attributes: 3,
                        bytes_per_interval: 1024,
                    }),
                    ..baseline.clone()
                },
                vec![EndpointDeviation::CompanionMultOutOfRange],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    max_packet_size: 1024,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 0,
                        attributes: 0x80,
                        bytes_per_interval: 0,
                    }),
                    ..baseline.clone()
                },
                vec![EndpointDeviation::CompanionReservedBits],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    attributes: 3,
                    max_packet_size: 1024,
                    interval: 1,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 0,
                        attributes: 0,
                        bytes_per_interval: 0,
                    }),
                    ..baseline.clone()
                },
                vec![EndpointDeviation::BytesPerIntervalOutOfRange],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    max_packet_size: 512,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 0,
                        attributes: 0,
                        bytes_per_interval: 0,
                    }),
                    ..baseline.clone()
                },
                vec![EndpointDeviation::PacketSizeOutOfRange],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    attributes: 0,
                    max_packet_size: 512,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 1,
                        attributes: 0,
                        bytes_per_interval: 1,
                    }),
                    ..baseline.clone()
                },
                vec![
                    EndpointDeviation::CompanionControlBurstNonzero,
                    EndpointDeviation::BytesPerIntervalOutOfRange,
                ],
            ),
        ];
        for (speed, endpoint, expected) in cases {
            assert_eq!(endpoint_deviations(speed, &endpoint).unwrap(), expected);
        }
        let tolerated = [
            (
                UsbSpeed::Full,
                EndpointEvidence {
                    attributes: 2,
                    max_packet_size: 64 | (1 << 11),
                    ..baseline.clone()
                },
                vec![
                    EndpointDeviation::MultiplierAtWrongSpeed,
                    EndpointDeviation::MultiplierAtWrongTransfer,
                ],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    attributes: 0x13,
                    max_packet_size: 1024,
                    interval: 1,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 0,
                        attributes: 0,
                        bytes_per_interval: 1024,
                    }),
                    ..baseline.clone()
                },
                vec![],
            ),
            (
                UsbSpeed::Super,
                EndpointEvidence {
                    attributes: 2,
                    max_packet_size: 1024,
                    interval: 16,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 0,
                        attributes: 0,
                        bytes_per_interval: 0,
                    }),
                    ..baseline.clone()
                },
                vec![],
            ),
            (
                UsbSpeed::SuperPlus,
                EndpointEvidence {
                    attributes: 2,
                    max_packet_size: 1024,
                    interval: 17,
                    companion: Some(EndpointCompanionEvidence {
                        max_burst: 0,
                        attributes: 0,
                        bytes_per_interval: 0,
                    }),
                    ..baseline.clone()
                },
                vec![EndpointDeviation::IntervalOutOfRange],
            ),
        ];
        for (speed, endpoint, expected) in tolerated {
            assert_eq!(endpoint_deviations(speed, &endpoint).unwrap(), expected);
        }

        let malformed = EndpointEvidence {
            attributes: 3,
            max_packet_size: 1024 | (3 << 11),
            ..baseline
        };
        assert!(endpoint_deviations(UsbSpeed::High, &malformed).is_err());

        let notification = Fixture::new();
        fs::write(notification.device.join("speed"), b"5000\n").unwrap();
        let mut descriptors = fs::read(notification.device.join("descriptors")).unwrap();
        descriptors[39] = 0x13;
        descriptors[40] = 0;
        descriptors[41] = 4;
        descriptors[42] = 1;
        descriptors.extend([6, 0x30, 0, 0, 0, 4]);
        descriptors[20] += 6;
        fs::write(notification.device.join("descriptors"), descriptors).unwrap();
        let snapshot = notification
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .expect("USB 3 notification interrupt encoding was refused by capture");
        assert_eq!(snapshot.interfaces[0].endpoints[0].attributes, 0x13);
        assert!(snapshot.interfaces[0].endpoints[0].deviations.is_empty());
        validate_root_snapshot(&snapshot).unwrap();
        for speed in ["10000\n", "20000\n"] {
            fs::write(notification.device.join("speed"), speed).unwrap();
            let snapshot = notification
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .expect("SuperSpeedPlus notification endpoint");
            assert_eq!(snapshot.speed, UsbSpeed::SuperPlus);
            validate_root_snapshot(&snapshot).unwrap();
        }

        let fixture = Fixture::new();
        let mut snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        assert!(!snapshot.interfaces[0].endpoints[0].deviations.is_empty());
        snapshot.interfaces[0].endpoints[0].deviations.clear();
        snapshot.configurations[0].interfaces[0].endpoints[0]
            .deviations
            .clear();
        assert!(
            validate_root_snapshot(&snapshot).is_err(),
            "erased deviation was accepted"
        );
    }

    #[test]
    fn every_speed_transfer_classification_row_has_an_exact_result() {
        // Independent handwritten USB table: production rules never select these inputs or
        // expectations. Tuple: speed, transfer, packet, interval, expected deviations.
        let expected_rows = [
            (UsbSpeed::Low, 0, 8, 0, vec![]),
            (
                UsbSpeed::Low,
                1,
                8,
                1,
                vec![EndpointDeviation::PacketSizeOutOfRange],
            ),
            (
                UsbSpeed::Low,
                2,
                8,
                0,
                vec![EndpointDeviation::PacketSizeOutOfRange],
            ),
            (UsbSpeed::Low, 3, 8, 10, vec![]),
            (UsbSpeed::Full, 0, 8, 0, vec![]),
            (UsbSpeed::Full, 1, 1023, 1, vec![]),
            (UsbSpeed::Full, 2, 64, 0, vec![]),
            (UsbSpeed::Full, 3, 64, 1, vec![]),
            (UsbSpeed::High, 0, 64, 0, vec![]),
            (UsbSpeed::High, 1, 1024, 1, vec![]),
            (UsbSpeed::High, 2, 512, 0, vec![]),
            (UsbSpeed::High, 3, 1024, 1, vec![]),
            (UsbSpeed::Super, 0, 512, 0, vec![]),
            (UsbSpeed::Super, 1, 1024, 1, vec![]),
            (UsbSpeed::Super, 2, 1024, 0, vec![]),
            (UsbSpeed::Super, 3, 1024, 1, vec![]),
            (UsbSpeed::SuperPlus, 0, 512, 0, vec![]),
            (UsbSpeed::SuperPlus, 1, 1024, 1, vec![]),
            (UsbSpeed::SuperPlus, 2, 1024, 0, vec![]),
            (UsbSpeed::SuperPlus, 3, 1024, 1, vec![]),
        ];
        assert_eq!(expected_rows.len(), 20);
        for (speed, transfer, packet, interval, expected) in expected_rows {
            let companion = matches!(speed, UsbSpeed::Super | UsbSpeed::SuperPlus).then_some(
                EndpointCompanionEvidence {
                    max_burst: 0,
                    attributes: 0,
                    bytes_per_interval: if matches!(transfer, 1 | 3) { packet } else { 0 },
                },
            );
            let endpoint = EndpointEvidence {
                address: 0x81,
                attributes: transfer,
                max_packet_size: packet,
                interval,
                descriptor_length: 7,
                audio_extension: Vec::new(),
                companion,
                deviations: Vec::new(),
            };
            assert_eq!(
                endpoint_deviations(speed, &endpoint).unwrap(),
                expected,
                "independent classification row disagreed for {speed:?} transfer {transfer}"
            );
        }

        for (speed, transfer, packet, interval) in
            [(UsbSpeed::Full, 2, 31, 0), (UsbSpeed::Low, 3, 8, 1)]
        {
            let endpoint = EndpointEvidence {
                address: 0x81,
                attributes: transfer,
                max_packet_size: packet,
                interval,
                descriptor_length: 7,
                audio_extension: Vec::new(),
                companion: None,
                deviations: Vec::new(),
            };
            assert_eq!(
                endpoint_deviations(speed, &endpoint).unwrap(),
                vec![if speed == UsbSpeed::Full {
                    EndpointDeviation::PacketSizeOutOfRange
                } else {
                    EndpointDeviation::IntervalOutOfRange
                }]
            );
        }
    }

    #[test]
    fn audio_nine_byte_endpoint_is_retained_and_recomputed() {
        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[32] = 0x01;
        descriptors[36] = 9;
        descriptors.splice(43..43, [0xaa, 0x55]);
        descriptors[20] += 2;
        fs::write(fixture.device.join("1-2:1.0/bInterfaceClass"), b"01\n").unwrap();
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        let endpoint = &snapshot.interfaces[0].endpoints[0];
        assert_eq!(endpoint.descriptor_length, 9);
        assert_eq!(endpoint.audio_extension, [0xaa, 0x55]);
        assert_eq!(
            configuration_retained_length(&snapshot.configurations[0]),
            Some(27)
        );
        validate_root_snapshot(&snapshot).unwrap();
    }

    #[test]
    fn class_specific_descriptors_are_dispatched_by_interface_class() {
        for (class, descriptor) in [
            (0x01, vec![9, 0x24, 1, 0, 1, 0, 0, 0, 0]),
            (0xff, vec![5, 0x24, 1, 0xaa, 0xbb]),
        ] {
            let fixture = Fixture::new();
            let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
            descriptors[32] = class;
            fs::write(
                fixture.device.join("1-2:1.0/bInterfaceClass"),
                format!("{class:02x}\n"),
            )
            .unwrap();
            descriptors.splice(36..36, descriptor.clone());
            descriptors[20] += descriptor.len() as u8;
            fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
            let result = fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap());
            assert!(
                result.is_ok(),
                "non-Communications class descriptor was not retained as opaque evidence"
            );
            let Ok(snapshot) = result else { return };
            assert_eq!(
                snapshot.interfaces[0].opaque_descriptors[0].bytes,
                descriptor
            );
            assert!(snapshot.interfaces[0].cdc_union.is_none());
        }
    }

    #[test]
    fn normalized_sysfs_graph_is_canonical_bidirectional_typed_and_same_device() {
        let fixture = Fixture::new();
        let base = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        let assert_raw_invalid = |snapshot: RootSnapshot, label: &str| {
            assert!(
                validate_root_snapshot(&snapshot).is_err(),
                "typed {label} was accepted"
            );
            assert!(
                serde_json::from_slice::<RootSnapshot>(&serde_json::to_vec(&snapshot).unwrap())
                    .is_err(),
                "raw {label} was accepted"
            );
        };

        let mut parent = base.clone();
        let object = parent
            .descendant_objects
            .iter()
            .find(|entry| entry.kind != DescendantKind::MembershipLink)
            .unwrap()
            .clone();
        let subsystem = parent
            .descendant_objects
            .iter()
            .find(|entry| {
                entry.kind == DescendantKind::MembershipLink
                    && entry.relationship_kind == DescendantRelationship::Subsystem
                    && Path::new(&entry.origin).parent() == Some(Path::new(&object.origin))
            })
            .unwrap()
            .clone();
        let prefix = Path::new("devices").join(&parent.incarnation.topology_path);
        let mut parent_object = object;
        parent_object.origin = format!("{}/extra/../object", prefix.display());
        let mut parent_link = subsystem;
        parent_link.origin = format!("{}/extra/../object/subsystem", prefix.display());
        parent
            .descendant_objects
            .extend([parent_object, parent_link]);
        parent
            .descendant_objects
            .sort_by(|left, right| left.origin.cmp(&right.origin));
        parent.declared_descendant_count = parent.descendant_objects.len() as u16;
        assert_raw_invalid(parent, "parent component");

        let mut indirect = base.clone();
        let interface_name = indirect.interfaces[0].name.clone();
        for entry in &mut indirect.descendant_objects {
            if entry.origin.ends_with(&interface_name) {
                entry.origin = format!(
                    "{}/indirect/{interface_name}",
                    Path::new("devices")
                        .join(&indirect.incarnation.topology_path)
                        .display()
                );
            } else if entry.origin.contains(&format!("{interface_name}/")) {
                entry.origin = entry.origin.replacen(
                    &format!("{interface_name}/"),
                    &format!("indirect/{interface_name}/"),
                    1,
                );
            }
        }
        assert_raw_invalid(indirect, "indirect current interface");

        let mut orphan = base.clone();
        let mut orphan_link = orphan
            .descendant_objects
            .iter()
            .find(|entry| {
                entry.kind == DescendantKind::MembershipLink
                    && entry.relationship_kind == DescendantRelationship::Subsystem
            })
            .unwrap()
            .clone();
        orphan_link.origin = format!(
            "{}/orphan/subsystem",
            Path::new("devices")
                .join(&orphan.incarnation.topology_path)
                .display()
        );
        orphan.descendant_objects.push(orphan_link);
        orphan
            .descendant_objects
            .sort_by(|left, right| left.origin.cmp(&right.origin));
        orphan.declared_descendant_count = orphan.descendant_objects.len() as u16;
        assert_raw_invalid(orphan, "orphan membership link");

        let mut swapped = base.clone();
        let link = swapped
            .descendant_objects
            .iter_mut()
            .find(|entry| entry.kind == DescendantKind::MembershipLink)
            .unwrap();
        link.relationship_kind = match link.relationship_kind {
            DescendantRelationship::Driver => DescendantRelationship::Subsystem,
            DescendantRelationship::Subsystem => DescendantRelationship::Driver,
        };
        assert_raw_invalid(swapped, "swapped relationship kind");

        let interface_origin = Path::new("devices")
            .join(&base.incarnation.topology_path)
            .join(&base.interfaces[0].name);
        let interface_driver_link = base
            .descendant_objects
            .iter()
            .position(|entry| {
                entry.kind == DescendantKind::MembershipLink
                    && entry.relationship_kind == DescendantRelationship::Driver
                    && Path::new(&entry.origin).parent() == Some(interface_origin.as_path())
            })
            .unwrap();

        let mut missing_driver_link = base.clone();
        missing_driver_link
            .descendant_objects
            .remove(interface_driver_link);
        missing_driver_link.declared_descendant_count =
            missing_driver_link.descendant_objects.len() as u16;
        assert_raw_invalid(missing_driver_link, "bound interface without driver link");

        let mut mismatched_driver = base.clone();
        let usb_target = mismatched_driver
            .saved_driver_targets
            .iter()
            .find(|target| target.driver == "usb")
            .unwrap()
            .object;
        let object = mismatched_driver
            .descendant_objects
            .iter_mut()
            .find(|entry| Path::new(&entry.origin) == interface_origin)
            .unwrap();
        object.driver = Some("usb".into());
        let link = &mut mismatched_driver.descendant_objects[interface_driver_link];
        link.relationship = "bus/usb/drivers/usb".into();
        link.target = Some(usb_target);
        assert_raw_invalid(
            mismatched_driver,
            "interface graph driver contradicting binding record",
        );

        let mut wrong_subsystem = base.clone();
        let object = wrong_subsystem
            .descendant_objects
            .iter_mut()
            .find(|entry| Path::new(&entry.origin) == interface_origin)
            .unwrap();
        object.relationship = "bus/net".into();
        let link = wrong_subsystem
            .descendant_objects
            .iter_mut()
            .find(|entry| {
                entry.relationship_kind == DescendantRelationship::Subsystem
                    && Path::new(&entry.origin).parent() == Some(interface_origin.as_path())
            })
            .unwrap();
        link.relationship = "bus/net".into();
        assert_raw_invalid(wrong_subsystem, "current interface outside USB subsystem");

        for relationship in [
            DescendantRelationship::Driver,
            DescendantRelationship::Subsystem,
        ] {
            let mut missing_root_link = base.clone();
            let root = Path::new("devices").join(&base.incarnation.topology_path);
            missing_root_link.descendant_objects.retain(|entry| {
                !(entry.kind == DescendantKind::MembershipLink
                    && entry.relationship_kind == relationship
                    && Path::new(&entry.origin).parent() == Some(root.as_path()))
            });
            missing_root_link.declared_descendant_count =
                missing_root_link.descendant_objects.len() as u16;
            assert_raw_invalid(missing_root_link, "missing root membership link");
        }

        let mut missing_parent = base.clone();
        let root_device = base.incarnation.kernel_object.device;
        let lower_origin = interface_origin.join("lower/missing-child");
        missing_parent.descendant_objects.extend([
            DescendantEvidence {
                object: KernelObjectIdentity {
                    device: root_device,
                    inode: 700,
                },
                kind: DescendantKind::SysfsObject,
                rdev: None,
                origin: lower_origin.to_string_lossy().into_owned(),
                relationship_kind: DescendantRelationship::Subsystem,
                relationship: "bus/usb-serial".into(),
                driver: None,
                target: Some(KernelObjectIdentity {
                    device: root_device,
                    inode: 701,
                }),
            },
            DescendantEvidence {
                object: KernelObjectIdentity {
                    device: root_device,
                    inode: 702,
                },
                kind: DescendantKind::MembershipLink,
                rdev: None,
                origin: lower_origin
                    .join("subsystem")
                    .to_string_lossy()
                    .into_owned(),
                relationship_kind: DescendantRelationship::Subsystem,
                relationship: "bus/usb-serial".into(),
                driver: None,
                target: Some(KernelObjectIdentity {
                    device: root_device,
                    inode: 701,
                }),
            },
        ]);
        missing_parent
            .descendant_objects
            .sort_by(|left, right| left.origin.cmp(&right.origin));
        missing_parent.declared_descendant_count = missing_parent.descendant_objects.len() as u16;
        assert_raw_invalid(missing_parent, "missing intermediate directory parent");

        let mut lower_driver = base.clone();
        let lower_origin = interface_origin.join("lower");
        let subsystem_target = KernelObjectIdentity {
            device: root_device,
            inode: 710,
        };
        let lower_driver_target = KernelObjectIdentity {
            device: root_device,
            inode: 711,
        };
        lower_driver.descendant_objects.extend([
            DescendantEvidence {
                object: KernelObjectIdentity {
                    device: root_device,
                    inode: 712,
                },
                kind: DescendantKind::SysfsObject,
                rdev: None,
                origin: lower_origin.to_string_lossy().into_owned(),
                relationship_kind: DescendantRelationship::Subsystem,
                relationship: "bus/usb-serial".into(),
                driver: Some("usb-serial".into()),
                target: Some(subsystem_target),
            },
            DescendantEvidence {
                object: KernelObjectIdentity {
                    device: root_device,
                    inode: 713,
                },
                kind: DescendantKind::MembershipLink,
                rdev: None,
                origin: lower_origin.join("driver").to_string_lossy().into_owned(),
                relationship_kind: DescendantRelationship::Driver,
                relationship: "bus/usb-serial/drivers/usb-serial".into(),
                driver: None,
                target: Some(lower_driver_target),
            },
            DescendantEvidence {
                object: KernelObjectIdentity {
                    device: root_device,
                    inode: 714,
                },
                kind: DescendantKind::MembershipLink,
                rdev: None,
                origin: lower_origin
                    .join("subsystem")
                    .to_string_lossy()
                    .into_owned(),
                relationship_kind: DescendantRelationship::Subsystem,
                relationship: "bus/usb-serial".into(),
                driver: None,
                target: Some(subsystem_target),
            },
        ]);
        lower_driver
            .descendant_objects
            .sort_by(|left, right| left.origin.cmp(&right.origin));
        lower_driver.declared_descendant_count = lower_driver.descendant_objects.len() as u16;
        assert!(
            validate_root_snapshot(&lower_driver).is_ok(),
            "a lower-namespace driver with checked identity was rejected"
        );
        let decoded =
            serde_json::from_slice::<RootSnapshot>(&serde_json::to_vec(&lower_driver).unwrap());
        assert!(
            decoded.is_ok(),
            "a lower-namespace driver failed its raw round trip: {decoded:?}"
        );
        assert_eq!(decoded.unwrap(), lower_driver);

        let mut wrong_usb_namespace = base.clone();
        let root = Path::new("devices").join(&base.incarnation.topology_path);
        let root_driver = wrong_usb_namespace
            .descendant_objects
            .iter_mut()
            .find(|entry| {
                entry.kind == DescendantKind::MembershipLink
                    && entry.relationship_kind == DescendantRelationship::Driver
                    && Path::new(&entry.origin).parent() == Some(root.as_path())
            })
            .unwrap();
        root_driver.relationship = format!(
            "bus/usb-serial/drivers/{}",
            wrong_usb_namespace
                .drivers
                .device_driver
                .as_deref()
                .unwrap()
        );
        assert_raw_invalid(wrong_usb_namespace, "root driver in a non-USB namespace");

        let mut conflicting_relationship_target = base.clone();
        let replacement_target = KernelObjectIdentity {
            device: root_device,
            inode: 1710,
        };
        let mut changed = 0;
        for entry in &mut conflicting_relationship_target.descendant_objects {
            let origin = Path::new(&entry.origin);
            if entry.relationship == "bus/usb"
                && (origin == interface_origin
                    || origin.parent() == Some(interface_origin.as_path()))
            {
                entry.target = Some(replacement_target);
                changed += 1;
            }
        }
        assert_eq!(
            changed, 2,
            "baseline lacks a complete interface USB relationship"
        );
        assert_raw_invalid(
            conflicting_relationship_target,
            "one relationship path with conflicting target identities",
        );

        let mut aliased_driver = base.clone();
        let mut alias = aliased_driver.descendant_objects[interface_driver_link].clone();
        alias.origin = interface_origin
            .join("driver-alias")
            .to_string_lossy()
            .into_owned();
        alias.relationship = "bus/usb/drivers/alias".into();
        aliased_driver.descendant_objects.push(alias);
        aliased_driver
            .descendant_objects
            .sort_by(|left, right| left.origin.cmp(&right.origin));
        aliased_driver.declared_descendant_count = aliased_driver.descendant_objects.len() as u16;
        assert_raw_invalid(aliased_driver, "aliased driver relationship");

        let mut foreign = base;
        foreign.descendant_objects[0].object.device =
            foreign.incarnation.kernel_object.device.saturating_add(1);
        assert_raw_invalid(foreign, "foreign descendant device");
    }

    #[test]
    fn normalized_snapshot_recomputes_declared_completeness() {
        let fixture = Fixture::new();
        let base = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();

        let mut with_alternate = base.clone();
        let mut alternate = with_alternate.interfaces[0].clone();
        alternate.name.clear();
        alternate.driver = None;
        alternate.alternate_setting = 1;
        alternate.declared_endpoint_count = 0;
        alternate.endpoints.clear();
        with_alternate.interfaces.push(alternate.clone());
        with_alternate.configurations[0].interfaces.push(alternate);
        with_alternate.configurations[0].total_length += 9;
        assert!(
            validate_root_snapshot(&with_alternate).is_err(),
            "alternate invented outside the raw descriptor stream was accepted"
        );

        let fixture = Fixture::new();
        let mut descriptors = fs::read(fixture.device.join("descriptors")).unwrap();
        descriptors[20] += 9;
        descriptors[30] = 1;
        descriptors.splice(27..27, [9, 4, 0, 0, 0, 0xff, 1, 2, 0]);
        fs::write(fixture.device.join("descriptors"), descriptors).unwrap();
        fs::write(fixture.device.join("1-2:1.0/bAlternateSetting"), b"1\n").unwrap();
        let mut non_current_binding = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();
        let driver = non_current_binding
            .interfaces
            .iter()
            .find(|interface| !interface.name.is_empty())
            .and_then(|interface| interface.driver.clone())
            .unwrap();
        let index = non_current_binding
            .interfaces
            .iter()
            .position(|interface| interface.name.is_empty())
            .unwrap();
        non_current_binding.interfaces[index].driver = Some(driver.clone());
        non_current_binding.configurations[0].interfaces[index].driver = Some(driver);
        assert!(
            validate_root_snapshot(&non_current_binding).is_err(),
            "binding evidence on a non-current active alternate was accepted"
        );

        let mut with_opaque = base.clone();
        let opaque = OpaqueDescriptorEvidence {
            descriptor_type: 0x21,
            length: 4,
            position: 36,
            owning_interface: Some((0, 0)),
            bytes: vec![4, 0x21, 0xaa, 0x55],
        };
        with_opaque.interfaces[0]
            .opaque_descriptors
            .push(opaque.clone());
        with_opaque.configurations[0].interfaces[0]
            .opaque_descriptors
            .push(opaque);
        with_opaque.configurations[0].total_length += 4;
        assert!(
            validate_root_snapshot(&with_opaque).is_err(),
            "opaque descriptor invented outside the raw stream was accepted"
        );

        let mut with_iad = base.clone();
        let iad = IadEvidence {
            first_interface: 0,
            interface_count: 1,
            function_class: 2,
            function_subclass: 2,
            function_protocol: 1,
        };
        with_iad.configurations[0].iads.push(iad);
        with_iad.interfaces[0].iad = Some(iad);
        with_iad.configurations[0].interfaces[0].iad = Some(iad);
        with_iad.configurations[0].total_length += 8;
        assert!(
            validate_root_snapshot(&with_iad).is_err(),
            "IAD invented outside the raw descriptor stream was accepted"
        );

        let mut partial = base.clone();
        partial
            .descendant_objects
            .retain(|entry| entry.kind != DescendantKind::MembershipLink);
        partial.declared_descendant_count = partial.descendant_objects.len() as u16;
        assert!(
            validate_root_snapshot(&partial).is_err(),
            "partial descendant graph was accepted"
        );

        let mut tty = base.clone();
        let fixture_device = tty.incarnation.kernel_object.device;
        let tty_target = KernelObjectIdentity {
            device: fixture_device,
            inode: 90,
        };
        tty.descendant_objects.push(DescendantEvidence {
            object: KernelObjectIdentity {
                device: fixture_device,
                inode: 91,
            },
            kind: DescendantKind::CharacterNode,
            rdev: None,
            origin: "devices/pci0000/usb1/1-2/ttyUSB0".into(),
            relationship_kind: DescendantRelationship::Subsystem,
            relationship: "bus/tty".into(),
            driver: None,
            target: Some(tty_target),
        });
        tty.descendant_objects.push(DescendantEvidence {
            object: KernelObjectIdentity {
                device: fixture_device,
                inode: 92,
            },
            kind: DescendantKind::MembershipLink,
            rdev: None,
            origin: "devices/pci0000/usb1/1-2/ttyUSB0/subsystem".into(),
            relationship_kind: DescendantRelationship::Subsystem,
            relationship: "bus/tty".into(),
            driver: None,
            target: Some(tty_target),
        });
        tty.declared_descendant_count = tty.descendant_objects.len() as u16;
        assert!(
            validate_root_snapshot(&tty).is_err(),
            "tty without rdev was accepted"
        );

        let mut unrelated = base.clone();
        unrelated.descendant_objects[0].origin = "devices/unrelated/object".into();
        unrelated.descendant_objects[1].origin = "devices/unrelated/object/subsystem".into();
        assert!(
            validate_root_snapshot(&unrelated).is_err(),
            "unrelated descendant origin was accepted"
        );

        let mut zeroed = base.clone();
        zeroed.descendant_objects.clear();
        zeroed.declared_descendant_count = 0;
        assert!(
            validate_root_snapshot(&zeroed).is_err(),
            "zero descendants with interfaces was accepted"
        );

        let mut inactive = base;
        inactive.descriptors[17] = 2;
        inactive.descriptors.extend([
            9, 2, 25, 0, 1, 2, 0, 0x80, 50, 9, 4, 0, 0, 1, 0xff, 1, 2, 0, 7, 5, 0x81, 2, 64, 0, 0,
        ]);
        let mut configuration = inactive.configurations[0].clone();
        configuration.value = 2;
        configuration.interfaces[0].configuration_value = 2;
        inactive.configurations.push(configuration);
        inactive.configuration_count = 2;
        inactive.incarnation.descriptors.configuration_count = 2;
        assert!(
            validate_root_snapshot(&inactive).is_err(),
            "inactive names and bindings were accepted"
        );
    }

    #[test]
    fn typed_valid_snapshot_round_trip_matrix() {
        let base_fixture = Fixture::new();
        let base = base_fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();

        let alternate_fixture = Fixture::new();
        let mut descriptors = fs::read(alternate_fixture.device.join("descriptors")).unwrap();
        descriptors[20] += 9;
        descriptors[30] = 1;
        descriptors.splice(27..27, [9, 4, 0, 0, 0, 0xff, 1, 2, 0]);
        fs::write(alternate_fixture.device.join("descriptors"), descriptors).unwrap();
        fs::write(
            alternate_fixture.device.join("1-2:1.0/bAlternateSetting"),
            b"1\n",
        )
        .unwrap();
        let alternate = alternate_fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();

        let maximum_fixture = Fixture::new();
        fs::write(
            maximum_fixture.device.join("bNumInterfaces"),
            format!("{MAX_INTERFACES_PER_DEVICE}\n"),
        )
        .unwrap();
        fs::write(
            maximum_fixture.device.join("1-2:1.0/bInterfaceSubClass"),
            b"00\n",
        )
        .unwrap();
        fs::write(
            maximum_fixture.device.join("1-2:1.0/bInterfaceProtocol"),
            b"00\n",
        )
        .unwrap();
        let total_length = 9 + 9 * MAX_INTERFACES_PER_DEVICE;
        let mut descriptors = vec![
            18,
            1,
            0,
            2,
            0,
            0,
            0,
            64,
            0x34,
            0x12,
            0x78,
            0x56,
            0,
            1,
            0,
            0,
            0,
            1,
            9,
            2,
            total_length as u8,
            (total_length >> 8) as u8,
            MAX_INTERFACES_PER_DEVICE as u8,
            1,
            0,
            0x80,
            50,
        ];
        for number in 0..MAX_INTERFACES_PER_DEVICE as u8 {
            descriptors.extend([9, 4, number, 0, 0, 0xff, 0, 0, 0]);
            if number == 0 {
                continue;
            }
            let name = format!("1-2:1.{number}");
            let interface = maximum_fixture.device.join(&name);
            fs::create_dir(&interface).unwrap();
            fs::set_permissions(&interface, fs::Permissions::from_mode(0o755)).unwrap();
            for (attribute, value) in [
                ("bInterfaceNumber", format!("{number:02x}\n")),
                ("bInterfaceClass", "ff\n".into()),
                ("bInterfaceSubClass", "00\n".into()),
                ("bInterfaceProtocol", "00\n".into()),
                ("bAlternateSetting", "0\n".into()),
            ] {
                fs::write(interface.join(attribute), value).unwrap();
                fs::set_permissions(interface.join(attribute), fs::Permissions::from_mode(0o644))
                    .unwrap();
            }
            symlink(
                maximum_fixture.sys.join("bus/usb"),
                interface.join("subsystem"),
            )
            .unwrap();
            symlink(
                maximum_fixture.sys.join("bus/usb/drivers/serial_driver"),
                interface.join("driver"),
            )
            .unwrap();
            symlink(
                &interface,
                maximum_fixture.sys.join("bus/usb/devices").join(name),
            )
            .unwrap();
        }
        fs::write(maximum_fixture.device.join("descriptors"), descriptors).unwrap();
        let maximum = maximum_fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap();

        for (label, snapshot) in [
            ("minimum interface count", base),
            ("nonzero alternate", alternate),
            ("maximum interface count", maximum),
        ] {
            validate_root_snapshot(&snapshot).unwrap();
            let encoded = serde_json::to_vec(&snapshot).unwrap();
            let decoded: RootSnapshot = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(
                decoded, snapshot,
                "typed-valid {label} changed on round trip"
            );
        }
    }

    #[test]
    fn descriptor_capture_byte_budget_is_complete() {
        fn extend_to(mut descriptors: Vec<u8>, target: usize) -> Vec<u8> {
            let additional = target - descriptors.len();
            let mut remaining = additional;
            while remaining != 0 {
                let length = remaining.min(u8::MAX as usize);
                assert!(length >= 2);
                descriptors.push(length as u8);
                descriptors.push(0x21);
                descriptors.resize(descriptors.len() + length - 2, 0x5a);
                remaining -= length;
            }
            let configuration_length = target - 18;
            descriptors[20..22].copy_from_slice(&(configuration_length as u16).to_le_bytes());
            descriptors
        }

        let exact = Fixture::new();
        let descriptors = fs::read(exact.device.join("descriptors")).unwrap();
        let descriptors = extend_to(descriptors, DESCRIPTOR_LIMIT);
        fs::write(exact.device.join("descriptors"), descriptors).unwrap();
        let snapshot = exact
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .expect("an exactly 8 KiB complete descriptor stream was refused");
        assert_eq!(snapshot.descriptors.len(), DESCRIPTOR_LIMIT);
        validate_root_snapshot(&snapshot).unwrap();

        let over = Fixture::new();
        let descriptors = fs::read(over.device.join("descriptors")).unwrap();
        let descriptors = extend_to(descriptors, DESCRIPTOR_LIMIT + 2);
        fs::write(over.device.join("descriptors"), descriptors).unwrap();
        let error = over
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::Unavailable);
    }

    #[test]
    fn capture_scalar_ranges_and_protocol_agreement_are_enforced() {
        for (attribute, value) in [
            ("busnum", "256\n"),
            ("devnum", "0\n"),
            ("bConfigurationValue", "256\n"),
            ("bNumInterfaces", "256\n"),
            ("speed", "65536\n"),
            ("speed", "123\n"),
        ] {
            let fixture = Fixture::new();
            fs::write(fixture.device.join(attribute), value).unwrap();
            assert!(
                fixture
                    .reader()
                    .read_root_snapshot(&BusId::parse("1-2").unwrap())
                    .is_err(),
                "capture accepted {attribute}={value:?}"
            );
        }

        let fixture = Fixture::new();
        fs::write(fixture.device.join("bDeviceProtocol"), b"01\n").unwrap();
        assert!(
            fixture
                .reader()
                .read_root_snapshot(&BusId::parse("1-2").unwrap())
                .is_err(),
            "device protocol mismatch was accepted"
        );
    }

    #[test]
    fn closing_observation_rejects_raw_descriptor_changes() {
        let fixture = Fixture::new();
        let descriptor_path = fixture.device.join("descriptors");
        let hook: FixtureHook = std::sync::Arc::new(move |point, _, _| {
            if point == FixtureHookPoint::ClosingObservation {
                let mut descriptors = fs::read(&descriptor_path).unwrap();
                descriptors[42] ^= 1;
                fs::write(&descriptor_path, descriptors).unwrap();
            }
        });
        let error = fixture
            .reader()
            .with_hook(hook)
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::Unavailable);
    }

    #[test]
    fn capture_retains_lower_driver_namespace_and_target_identity() {
        let fixture = Fixture::new();
        let namespace = fixture.sys.join("bus/usb-serial");
        let drivers = namespace.join("drivers");
        let driver = drivers.join("usb-serial");
        fs::create_dir_all(&driver).unwrap();
        for directory in [&namespace, &drivers, &driver] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let lower = fixture.device.join("1-2:1.0/lower");
        fs::create_dir(&lower).unwrap();
        fs::set_permissions(&lower, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&namespace, lower.join("subsystem")).unwrap();
        symlink(&driver, lower.join("driver")).unwrap();

        let snapshot = fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .expect("capture rejected a valid lower driver namespace");
        let lower_object = snapshot
            .descendant_objects
            .iter()
            .find(|entry| {
                entry.origin.ends_with("1-2:1.0/lower") && entry.kind == DescendantKind::SysfsObject
            })
            .unwrap();
        assert_eq!(lower_object.driver.as_deref(), Some("usb-serial"));
        assert_eq!(lower_object.relationship, "bus/usb-serial");
        assert!(snapshot.descendant_objects.iter().any(|entry| {
            entry.relationship_kind == DescendantRelationship::Driver
                && entry.relationship == "bus/usb-serial/drivers/usb-serial"
                && entry.target.is_some()
        }));
        assert!(
            snapshot
                .saved_driver_targets
                .iter()
                .all(|target| target.driver != "usb-serial"),
            "lower driver leaked into top-level USB restoration targets"
        );
        validate_root_snapshot(&snapshot).unwrap();
    }

    #[test]
    fn public_inventory_snapshot_does_not_substitute_for_root_snapshot() {
        let fixture = Fixture::new();
        let inventory = LinuxSysfs::with_roots(
            fixture.sys.join("bus/usb/devices"),
            fixture.sys.join("devices"),
            &fixture.sys,
            BootIdentityValue::Known("boot-a".into()),
        );
        assert!(inventory.snapshot(&BusId::parse("1-2").unwrap()).is_ok());
        fs::remove_file(fixture.device.join("speed")).unwrap();
        assert!(fixture
            .reader()
            .read_root_snapshot(&BusId::parse("1-2").unwrap())
            .is_err());
    }
}
