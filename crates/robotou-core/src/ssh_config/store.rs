//! Checked publication of prepared SSH configuration bytes.
//!
//! Publication uses a private same-directory staging file and an atomic rename/link operation.
//! Atomic visibility is distinct from power-loss durability: a failure while flushing a directory
//! after publication returns [`SaveOutcome::CommittedWithWarning`]. Content comparison plus rename
//! is optimistic concurrency, not an operating-system compare-and-swap; an unrelated process can
//! still race after the final comparison. Serialization is in-process only and is keyed by the
//! opened home directory's identity. No backup is created. Extended attributes other than a
//! POSIX access ACL are not copied, so a replacement receives filesystem defaults (for example the
//! directory's default SELinux label).

#[cfg(target_os = "linux")]
mod unix;
#[cfg(windows)]
mod windows;

use super::{ConfigError, PreparedChange};

#[derive(Debug)]
pub enum SaveOutcome {
    Unchanged,
    Committed,
    CommittedWithWarning(std::io::Error),
}

impl PartialEq for SaveOutcome {
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Unchanged, Self::Unchanged)
                | (Self::Committed, Self::Committed)
                | (Self::CommittedWithWarning(_), Self::CommittedWithWarning(_))
        )
    }
}

impl Eq for SaveOutcome {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Linux,
    Windows,
    OtherUnix,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Save,
    Unchanged,
    Unsupported,
    CannotCheckSecurityMetadata,
}

const fn route(platform: Platform, no_op: bool) -> Route {
    match platform {
        Platform::Linux if no_op => Route::Unchanged,
        Platform::Linux => Route::Save,
        Platform::Windows => Route::Unsupported,
        Platform::OtherUnix => Route::CannotCheckSecurityMetadata,
        Platform::Other => Route::Unsupported,
    }
}

const fn current_platform() -> Platform {
    if cfg!(target_os = "linux") {
        Platform::Linux
    } else if cfg!(windows) {
        Platform::Windows
    } else if cfg!(unix) {
        Platform::OtherUnix
    } else {
        Platform::Other
    }
}

/// Saves a prepared edit after repeating filesystem checks and running `admission` immediately
/// before publication. Errors before publication leave the config bytes unchanged and never retry.
pub fn save_checked<F>(prepared: PreparedChange, admission: F) -> Result<SaveOutcome, ConfigError>
where
    F: FnOnce() -> Result<(), ConfigError>,
{
    let no_op = !prepared.changed || prepared.bytes == prepared.snapshot.bytes;
    match route(current_platform(), no_op) {
        Route::Save => platform_save(prepared, admission),
        Route::Unchanged => Ok(SaveOutcome::Unchanged),
        Route::Unsupported => Err(ConfigError::Unsupported),
        Route::CannotCheckSecurityMetadata => Err(ConfigError::CannotCheckSecurityMetadata),
    }
}

#[cfg(target_os = "linux")]
fn platform_save<F>(prepared: PreparedChange, admission: F) -> Result<SaveOutcome, ConfigError>
where
    F: FnOnce() -> Result<(), ConfigError>,
{
    unix::save(prepared, admission)
}

#[cfg(windows)]
fn platform_save<F>(prepared: PreparedChange, admission: F) -> Result<SaveOutcome, ConfigError>
where
    F: FnOnce() -> Result<(), ConfigError>,
{
    windows::save(prepared, admission)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn platform_save<F>(_prepared: PreparedChange, _admission: F) -> Result<SaveOutcome, ConfigError>
where
    F: FnOnce() -> Result<(), ConfigError>,
{
    Err(ConfigError::Unsupported)
}

#[cfg(test)]
mod routing_tests {
    use super::*;

    #[test]
    fn windows_routing_refuses_before_noop_shortcut() {
        assert_eq!(route(Platform::Windows, true), Route::Unsupported);
        assert_eq!(route(Platform::Windows, false), Route::Unsupported);
        assert_eq!(route(Platform::Linux, true), Route::Unchanged);
        assert_eq!(route(Platform::Linux, false), Route::Save);
        assert_eq!(
            route(Platform::OtherUnix, true),
            Route::CannotCheckSecurityMetadata
        );
    }
}
