//! Which plugins are enabled, with the permissions granted when they were. Kept in
//! `<data>/plugins.json`. A plugin asking for other permissions than those granted is not run
//! until it is enabled again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::manifest::{Manifest, Permission};

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    /// Plugin name → the permissions granted, as written in `plugin.toml`.
    #[serde(default)]
    enabled: BTreeMap<String, Vec<String>>,
}

/// Whether a plugin may run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    Disabled,
    Enabled,
    /// Enabled once, but it asks for other permissions now.
    AsksForMore,
}

#[derive(Debug)]
pub struct Grants {
    path: PathBuf,
    file: File,
}

impl Grants {
    /// The grants kept at `path`; none when it does not exist or cannot be read.
    pub fn load(path: &Path) -> Grants {
        let file = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Grants {
            path: path.to_path_buf(),
            file,
        }
    }

    pub fn standing(&self, manifest: &Manifest) -> Standing {
        match self.file.enabled.get(&manifest.name) {
            None => Standing::Disabled,
            Some(granted) if *granted == texts(&manifest.permissions) => Standing::Enabled,
            Some(_) => Standing::AsksForMore,
        }
    }

    /// Enables the plugin with what it asks for now, and saves.
    pub fn enable(&mut self, manifest: &Manifest) -> Result<()> {
        self.file
            .enabled
            .insert(manifest.name.clone(), texts(&manifest.permissions));
        self.save()
    }

    /// Disables `name`, and saves. False when it was not enabled.
    pub fn disable(&mut self, name: &str) -> Result<bool> {
        let was = self.file.enabled.remove(name).is_some();
        if was {
            self.save()?;
        }
        Ok(was)
    }

    fn save(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(&self.file)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path).with_context(|| self.path.display().to_string())
    }
}

fn texts(permissions: &[Permission]) -> Vec<String> {
    permissions.iter().map(Permission::as_text).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(permissions: &str) -> Manifest {
        Manifest::parse(&format!(
            "name = \"p\"\ncommand = [\"x\"]\npermissions = [{permissions}]\n"
        ))
        .unwrap()
    }

    #[test]
    fn enabling_grants_what_it_asks_for_and_asking_for_more_disables_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join("plugins.json");
        let mut grants = Grants::load(&path);
        let reads = manifest("\"read-files\"");
        assert_eq!(grants.standing(&reads), Standing::Disabled);
        grants.enable(&reads).unwrap();
        assert_eq!(grants.standing(&reads), Standing::Enabled);

        // Kept across runs.
        let mut grants = Grants::load(&path);
        assert_eq!(grants.standing(&reads), Standing::Enabled);
        let more = manifest("\"read-files\", \"run\"");
        assert_eq!(grants.standing(&more), Standing::AsksForMore);
        assert!(grants.disable("p").unwrap());
        assert!(!grants.disable("p").unwrap());
        assert_eq!(Grants::load(&path).standing(&reads), Standing::Disabled);
    }
}
