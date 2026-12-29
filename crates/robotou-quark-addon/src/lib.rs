//! Bundled Quark Drive add-on. Only the local client talks to Quark.
use robotou_addon_api::{
    AddonDescriptor, AddonId, AddonLifecycle, AddonRegistration, CommandDescriptor, CommandTarget,
    DataRootDescriptor, DataRootId, Registry, RegistryError,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

mod client;
pub use client::{Client, Failure};
/// Optional Linux helper bundled by the desktop release build.
pub const WORKSPACE_HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quark-workspace"));

#[derive(Default)]
struct Lifecycle(Mutex<Option<PathBuf>>);

impl AddonLifecycle for Lifecycle {
    fn set_data_root(&self, _: &DataRootId, path: &Path) -> Result<(), String> {
        *self
            .0
            .lock()
            .map_err(|_| "Quark data directory unavailable")? = Some(path.into());
        Ok(())
    }

    fn start(&self) -> Result<(), String> {
        let root = self
            .0
            .lock()
            .map_err(|_| "Quark data directory unavailable")?
            .clone();
        if let Some(root) = root {
            client::start(root).map_err(|_| "Quark plugin could not start")?;
        }
        Ok(())
    }

    fn shutdown(&self) {
        client::shutdown();
    }
}

pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.register(AddonRegistration {
        descriptor: AddonDescriptor {
            id: AddonId::new("quark").unwrap(),
            title: "Quark Drive",
            icon: "☁",
            command_namespace: "quark",
            commands: vec![CommandDescriptor {
                // Preserve the existing command id for key bindings and scripts.
                id: "drive.quark",
                title: "Quark Drive",
                args: None,
                slash: Some("quark"),
                target: CommandTarget::Overlay,
                validator: None,
            }],
            views: vec![],
            launchers: vec![],
            keys: vec![],
            settings: vec![],
            data_roots: vec![DataRootDescriptor {
                id: DataRootId::new("profile").unwrap(),
                directory: "quark",
                vault_file: None,
            }],
        },
        lifecycle: Arc::new(Lifecycle::default()),
    })
}
