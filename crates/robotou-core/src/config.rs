//! The shared location of user configuration (not session data).
use std::path::PathBuf;

pub fn config_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "robotou").map(|d| d.config_dir().to_path_buf())
}

pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|p| p.join("config.toml"))
}
pub fn keymap_path() -> Option<PathBuf> {
    config_dir().map(|p| p.join("keymap.toml"))
}
