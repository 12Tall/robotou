//! Where robotou keeps user configuration and data (sessions, logs, downloads fallback).
//!
//! By default these are the platform folders from `directories`. Setting [`HOME_ENV`] to a
//! folder puts everything under it instead: `<it>/config` and `<it>/data`. Tests use it to keep a
//! run away from the user's real folders, which Windows offers no other way to redirect.
use std::ffi::OsString;
use std::path::PathBuf;

/// Environment variable that, when set and not empty, overrides every robotou folder.
pub const HOME_ENV: &str = "ROBOTOU_HOME";

/// Public Microsoft OAuth registration used by Mail and Outlook Calendar by default.
/// Each module requests its own scopes and maintains its own authorization.
pub const THUNDERBIRD_MICROSOFT: &str = "9e5f94bc-e8a4-4e73-b8be-63364c29d753";

/// The two kinds of folder robotou keeps.
#[derive(Clone, Copy)]
enum Kind {
    Config,
    Data,
}

fn resolve(home: Option<OsString>, kind: Kind) -> Option<PathBuf> {
    if let Some(home) = home.filter(|value| !value.is_empty()) {
        let sub = match kind {
            Kind::Config => "config",
            Kind::Data => "data",
        };
        return Some(PathBuf::from(home).join(sub));
    }
    let dirs = directories::ProjectDirs::from("", "", "robotou")?;
    Some(match kind {
        Kind::Config => dirs.config_dir().to_path_buf(),
        Kind::Data => dirs.data_dir().to_path_buf(),
    })
}

/// The folder for `config.toml` and `keymap.toml`. `None` when there is no home directory.
pub fn config_dir() -> Option<PathBuf> {
    resolve(std::env::var_os(HOME_ENV), Kind::Config)
}

/// The folder for sessions, logs and other files robotou writes itself. `None` when there is
/// no home directory.
pub fn data_dir() -> Option<PathBuf> {
    resolve(std::env::var_os(HOME_ENV), Kind::Data)
}

pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|p| p.join("config.toml"))
}

/// The text of `config.toml`, or empty text when it does not exist or cannot be read.
pub fn user_config_text() -> String {
    config_path()
        .filter(|path| path.exists())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default()
}

pub fn keymap_path() -> Option<PathBuf> {
    config_dir().map(|p| p.join("keymap.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_override_puts_config_and_data_under_it() {
        let home = Some(OsString::from("/tmp/robotou-home"));
        assert_eq!(
            resolve(home.clone(), Kind::Config),
            Some(PathBuf::from("/tmp/robotou-home").join("config"))
        );
        assert_eq!(
            resolve(home, Kind::Data),
            Some(PathBuf::from("/tmp/robotou-home").join("data"))
        );
    }

    #[test]
    fn empty_override_uses_the_platform_folders() {
        let platform = directories::ProjectDirs::from("", "", "robotou");
        assert_eq!(
            resolve(Some(OsString::new()), Kind::Data),
            platform.as_ref().map(|d| d.data_dir().to_path_buf())
        );
        assert_eq!(
            resolve(None, Kind::Config),
            platform.map(|d| d.config_dir().to_path_buf())
        );
    }
}
