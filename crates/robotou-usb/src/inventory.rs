use crate::{BusId, DeviceIncarnation, UsbError, UsbId};
use serde::{Deserialize, Serialize};

/// A device interface and its current driver, if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterfaceDriver {
    pub interface: String,
    pub class: Option<u8>,
    pub driver: Option<String>,
}

/// Conservative read-only eligibility information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Safety {
    Eligible,
    /// Bound to usbip-host without a known robotou lease.
    ForeignExport,
    /// Safety-critical facts were missing, changed, or could not be inspected.
    Unknown(String),
    Unavailable(String),
}

/// One non-hub USB device from the read-only inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbDevice {
    pub busid: BusId,
    pub busnum: u16,
    pub devnum: u16,
    pub id: UsbId,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
    pub serial_display: Option<String>,
    pub device_class: Option<u8>,
    pub driver: Option<String>,
    pub interfaces: Vec<InterfaceDriver>,
    pub safety: Safety,
    pub incarnation: DeviceIncarnation,
}

impl UsbDevice {
    pub fn attachable(&self) -> bool {
        self.safety == Safety::Eligible && self.incarnation.reusable()
    }
}

/// Original bindings captured before mutation. Pass 1 only models this boundary.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverSnapshot {
    pub busid: Option<BusId>,
    pub device_driver: Option<String>,
    pub interfaces: Vec<InterfaceDriver>,
}

/// A typed VHCI row. Population is implemented with the importer in a later pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhciPort {
    pub controller: String,
    pub port: u16,
    pub busid: Option<BusId>,
}

/// Read-only USB kernel state. Implementations must not mutate sysfs.
pub trait SysfsRead: Send + Sync {
    fn inventory(&self) -> Result<Vec<UsbDevice>, UsbError>;

    fn snapshot(&self, _busid: &BusId) -> Result<DriverSnapshot, UsbError> {
        Err(UsbError::unsupported())
    }

    fn vhci_ports(&self) -> Result<Vec<VhciPort>, UsbError> {
        Err(UsbError::unsupported())
    }
}
