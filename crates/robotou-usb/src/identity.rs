use crate::{UsbError, UsbErrorKind};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A normalized USB vendor/product selector.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsbId {
    pub vendor: u16,
    pub product: u16,
}

impl UsbId {
    /// Parse exactly `vvvv:pppp`, accepting either ASCII hex case.
    pub fn parse(value: &str) -> Result<Self, UsbError> {
        let bytes = value.as_bytes();
        if bytes.len() != 9
            || bytes[4] != b':'
            || !bytes[..4].iter().all(u8::is_ascii_hexdigit)
            || !bytes[5..].iter().all(u8::is_ascii_hexdigit)
        {
            return Err(UsbError::new(
                UsbErrorKind::InvalidId,
                "USB id must be four hex digits:four hex digits",
            ));
        }
        let vendor = u16::from_str_radix(&value[..4], 16)
            .map_err(|_| UsbError::new(UsbErrorKind::InvalidId, "invalid USB vendor identifier"))?;
        let product = u16::from_str_radix(&value[5..], 16).map_err(|_| {
            UsbError::new(UsbErrorKind::InvalidId, "invalid USB product identifier")
        })?;
        Ok(Self { vendor, product })
    }
}

impl FromStr for UsbId {
    type Err = UsbError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl fmt::Display for UsbId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vendor, self.product)
    }
}

impl fmt::Debug for UsbId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// A validated USB device bus id.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BusId(String);

impl BusId {
    pub const MAX_LEN: usize = 31;

    pub fn parse(value: &str) -> Result<Self, UsbError> {
        let valid = value.len() <= Self::MAX_LEN
            && value.split_once('-').is_some_and(|(bus, ports)| {
                !bus.is_empty()
                    && bus.bytes().all(|byte| byte.is_ascii_digit())
                    && !ports.is_empty()
                    && ports.split('.').all(|port| {
                        !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
                    })
                    && !ports.contains('-')
            });
        if !valid {
            return Err(UsbError::new(
                UsbErrorKind::InvalidBusId,
                "invalid USB device busid",
            ));
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for BusId {
    type Err = UsbError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl TryFrom<String> for BusId {
    type Error = UsbError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<BusId> for String {
    fn from(value: BusId) -> Self {
        value.0
    }
}

impl fmt::Display for BusId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for BusId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BusId").field(&self.0).finish()
    }
}

/// Boot evidence is separate from inventory. Missing evidence forbids identity reuse.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum BootIdentityValue {
    Known(String),
    Uncertain,
}

/// Provider for the one approved fixed `/proc/sys/kernel/random/boot_id` read.
pub trait BootIdentity: Send + Sync {
    fn identity(&self) -> BootIdentityValue;
}

/// Descriptor evidence kept independently from display strings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescriptorEvidence {
    pub bcd_device: u16,
    pub device_class: u8,
    pub configuration_count: u8,
}

/// Identity of the opened kernel object, used to revalidate continuity before mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelObjectIdentity {
    pub device: u64,
    pub inode: u64,
}

/// Facts that distinguish the current occupant of a topology location.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceIncarnation {
    pub boot: BootIdentityValue,
    pub topology_path: String,
    pub busid: BusId,
    pub busnum: u16,
    pub devnum: u16,
    pub id: UsbId,
    /// Raw bytes, kept separate from display normalization.
    pub serial: Option<Vec<u8>>,
    /// True when serial evidence exceeded the identity bound and cannot prove reuse.
    pub serial_truncated: bool,
    pub descriptors: DescriptorEvidence,
    /// The pinned sysfs directory object. Revalidation must compare this before mutation.
    pub kernel_object: KernelObjectIdentity,
}

impl DeviceIncarnation {
    /// Uncertain boot or lossy identity evidence can be listed, but not reused for mutation.
    pub fn reusable(&self) -> bool {
        matches!(self.boot, BootIdentityValue::Known(_)) && !self.serial_truncated
    }
}
