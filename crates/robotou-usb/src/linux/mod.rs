//! Linux-only, read-only USB inventory.

mod sysfs;

pub use sysfs::{LinuxSysfs, SystemBootIdentity};

#[cfg(test)]
pub(crate) use sysfs::test_root_hub_name;
