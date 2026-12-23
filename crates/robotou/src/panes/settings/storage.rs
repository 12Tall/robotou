//! Validated, optimistic-concurrency saves. Draft text is never TOML-reserialized.
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use robotou_core::keymap::Keymap;
use robotou_core::t;

pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Config,
    Keymap,
}
impl FileKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Config => "config.toml",
            Self::Keymap => "keymap.toml",
        }
    }
    pub fn validate(self, text: &str) -> Result<()> {
        if text.len() > MAX_CONFIG_BYTES {
            bail!(t!("configuration exceeds the 1 MiB limit"));
        }
        match self {
            Self::Config => {
                crate::autostart::enabled(text)?;
                crate::sync_hub::Settings::read(text)?;
                robotou_lsp::LspConfig::from_toml(text)?;
                robotou_agent::config::AgentSettings::from_toml(text)
                    .map_err(anyhow::Error::msg)?;
                robotou_browser::pane::Settings::default()
                    .with_config(text)
                    .map_err(anyhow::Error::msg)?;
                crate::preview::Settings::from_toml(text).map_err(anyhow::Error::msg)?;
                robotou_remote::hosts::profiles_from_toml(text).map_err(anyhow::Error::msg)?;
                crate::persist::files_icons(text).map_err(anyhow::Error::msg)?;
                crate::persist::ui_launcher_order(text).map_err(anyhow::Error::msg)?;
                crate::persist::ui_hints(text).map_err(anyhow::Error::msg)?;
                crate::persist::ui_scrollbars(text).map_err(anyhow::Error::msg)?;
                crate::persist::ui_tooltips(text).map_err(anyhow::Error::msg)?;
                crate::persist::ui_status_metrics(text).map_err(anyhow::Error::msg)?;
                crate::persist::terminal_config(text).map_err(anyhow::Error::msg)?;
                robotou_core::i18n::setting_from_toml(text).map_err(anyhow::Error::msg)?;
                crate::update::settings_from_toml(text).map_err(anyhow::Error::msg)?;
                if let (_, Some(err)) = crate::persist::preset_keymap(text) {
                    bail!(err);
                }
            }
            Self::Keymap => Keymap::defaults().merge_toml(text)?,
        }
        Ok(())
    }
}

/// None distinguishes a missing file from an existing empty file.
pub(super) fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        bail!(t!(
            "{path} is not a regular file (symlinks are not edited here)",
            path = path.display()
        ));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CONFIG_BYTES {
        bail!(t!("configuration exceeds the 1 MiB limit"));
    }
    Ok(Some(bytes))
}

pub struct Document {
    pub path: PathBuf,
    pub kind: FileKind,
    baseline: Option<Vec<u8>>,
}
impl Document {
    pub fn load(dir: &Path, kind: FileKind) -> Result<(Self, String)> {
        let path = dir.join(kind.name());
        let baseline = read_bytes(&path)?;
        let text = String::from_utf8(baseline.clone().unwrap_or_default())
            .context(t!("configuration is not UTF-8"))?;
        Ok((
            Self {
                path,
                kind,
                baseline,
            },
            text,
        ))
    }

    pub fn changed(&self, text: &str) -> bool {
        self.baseline.as_deref().unwrap_or_default() != text.as_bytes()
    }
    pub fn missing(&self) -> bool {
        self.baseline.is_none()
    }
    pub fn text(&self) -> &str {
        std::str::from_utf8(self.baseline.as_deref().unwrap_or_default())
            .expect("loaded or saved UTF-8")
    }

    /// Compare just before replacement. Non-cooperating external writers can still race the final
    /// check/rename; an atomic rename prevents partial files, not concurrent-writer serialization.
    pub fn save(&mut self, text: &str) -> Result<()> {
        self.kind.validate(text)?;
        self.check_conflict()?;
        let permissions = match fs::metadata(&self.path) {
            Ok(metadata) => {
                if metadata.permissions().readonly() {
                    bail!(t!("configuration file is read-only"));
                }
                Some(metadata.permissions())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let parent = self
            .path
            .parent()
            .context(t!("configuration has no parent directory"))?;
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(text.as_bytes())?;
        if let Some(permissions) = permissions {
            temp.as_file().set_permissions(permissions)?;
        }
        temp.as_file().sync_all()?;
        self.check_conflict()?;
        let login = if self.kind == FileKind::Config {
            let on = crate::autostart::enabled(text)?;
            (crate::autostart::enabled(self.text()).unwrap_or(false) != on).then_some(on)
        } else {
            None
        };
        if let Some(on) = login {
            crate::autostart::apply(on)?;
        }
        let saved = if self.baseline.is_none() {
            temp.persist_noclobber(&self.path)
        } else {
            temp.persist(&self.path)
        };
        if let Err(err) = saved {
            if let Some(on) = login {
                crate::autostart::apply(!on)?;
            }
            return Err(err.error.into());
        }
        self.baseline = Some(text.as_bytes().to_vec());
        Ok(())
    }
    fn check_conflict(&self) -> Result<()> {
        if read_bytes(&self.path)? != self.baseline {
            bail!(t!("file changed externally; reload to review the current file before saving (no overwrite performed)"));
        }
        Ok(())
    }
}
