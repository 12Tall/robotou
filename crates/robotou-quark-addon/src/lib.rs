//! Bundled Quark Drive add-on. Only the local client talks to Quark.
use robotou_addon_api::{
    AddonDescriptor, AddonId, AddonLifecycle, AddonRegistration, CommandDescriptor, CommandTarget,
    Registry, RegistryError,
};
use std::sync::Arc;

mod native;
pub use native::{Client, Failure, QrApp, REDIRECT};
#[cfg(feature = "sandbox")]
pub mod sandbox;

struct Lifecycle;
impl AddonLifecycle for Lifecycle {
    fn start(&self) -> Result<(), String> {
        Ok(())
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
            data_roots: vec![],
        },
        lifecycle: Arc::new(Lifecycle),
    })
}
