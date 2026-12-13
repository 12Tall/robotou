use crate::{SysfsRead, UsbDevice, UsbError};

/// Non-Linux backend: unsupported is an error, never an empty successful inventory.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnsupportedSysfs;

impl SysfsRead for UnsupportedSysfs {
    fn inventory(&self) -> Result<Vec<UsbDevice>, UsbError> {
        Err(UsbError::unsupported())
    }
}
