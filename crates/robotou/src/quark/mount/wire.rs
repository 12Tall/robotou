//! Shared by the controller and the compact Linux workspace helper.
use serde::{Deserialize, Serialize};
use std::time::Duration;

// RQW3 only. The controller rejected the request before making any change.
pub(crate) const BUSY_FRAME: u32 = u32::MAX - 1;
pub(crate) const SHARED_HELLO: &[u8; 4] = b"RQW3";
pub(crate) const HELLO: &[u8; 4] = b"RQD1";
pub(crate) const READY: &[u8; 4] = b"OPEN";
// Only fixed status words cross the boundary. Never display helper stderr,
// SSH banners, workspace paths or arbitrary remote text as a diagnostic.
pub(crate) const DEVICE: &[u8; 4] = b"!DEV";
pub(crate) const BAD_ROOT: &[u8; 4] = b"!DIR";
pub(crate) const BAD_PATH: &[u8; 4] = b"!PTH";
pub(crate) const OCCUPIED: &[u8; 4] = b"!USE";
pub(crate) const NOT_EMPTY: &[u8; 4] = b"!DAT";
pub(crate) const SESSION: &[u8; 4] = b"!MNT";

pub(crate) const CHUNK: u32 = 1024 * 1024;
pub(crate) const POLL: Duration = Duration::from_millis(100);
#[derive(Serialize, Deserialize)]
pub(crate) struct Node {
    pub(crate) parent: u32,
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) dir: bool,
}

pub(crate) const RW_HELLO: &[u8; 4] = b"RQW2";

pub(crate) const MAX_COPY: u64 = 256 * 1024 * 1024;
pub(crate) const MAX_ITEMS: usize = 512;
pub(crate) fn normal_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && !matches!(name, "." | "..")
        && !name.eq_ignore_ascii_case(".git")
        && !name.ends_with(['.', ' '])
}

pub(crate) const RECOVERY: &str = "Robotou-Recovery";
pub(crate) const CREATE: u32 = 1;
pub(crate) const WRITE: u32 = 2;
pub(crate) const RESIZE: u32 = 3;
pub(crate) const COMMIT: u32 = 4;
pub(crate) const UNLINK: u32 = 5;
pub(crate) const MKDIR: u32 = 6;
pub(crate) const RMDIR: u32 = 7;
pub(crate) const RENAME: u32 = 8;
pub(crate) const SYNC: u32 = 9;
pub(crate) const ACQUIRE: u32 = 10;
pub(crate) const RELEASE: u32 = 11;
pub(crate) const MASK: u32 = (1 << 28) - 1;

pub(crate) fn writable_name(name: &str) -> bool {
    normal_name(name)
        && !name.eq_ignore_ascii_case(RECOVERY)
        && !name.contains(['*', '?', '"', '|', '<', '>'])
}
