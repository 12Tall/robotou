//! Bundled Mail add-on: terminal UI, loopback Web UI, and Mail-scoped agent.

use std::sync::Arc;

use robotou_addon_api::{
    AddonDescriptor, AddonId, AddonLifecycle, AddonRegistration, LauncherDescriptor, LauncherId,
    Registry, SettingsContribution, SettingsId, ViewId,
};

pub mod agent;
pub mod tui;
pub mod web;

#[derive(Default)]
struct MailLifecycle;

impl AddonLifecycle for MailLifecycle {
    fn start(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Registers the bundled Mail descriptor with the host add-on registry.
pub fn register(registry: &mut Registry) -> Result<(), robotou_addon_api::RegistryError> {
    registry.register(AddonRegistration {
        descriptor: AddonDescriptor {
            id: AddonId::new("mail").expect("static add-on ID"),
            title: "Mail",
            icon: "✉",
            command_namespace: "mail",
            launchers: vec![LauncherDescriptor {
                id: LauncherId::new("mail").expect("static launcher ID"),
                view: ViewId::new("main").expect("static view ID"),
                title: "Mail",
                description: "Open Mail",
                command: "mail.open",
            }],
            settings: vec![SettingsContribution {
                id: SettingsId::new("accounts").expect("static settings ID"),
                title: "Mail settings",
                view: ViewId::new("settings").expect("static view ID"),
            }],
        },
        lifecycle: Arc::new(MailLifecycle),
    })
}
