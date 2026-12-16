//! Bundled OTP add-on. Only the local pane receives the vault path, never an external plugin.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use robotou_addon_api::{
    AddonDescriptor, AddonId, AddonLifecycle, AddonRegistration, CommandDescriptor, CommandTarget,
    DataRootDescriptor, DataRootId, LauncherDescriptor, LauncherId, LauncherLayout, Registry,
    RegistryError, ViewDescriptor, ViewId,
};
use robotou_core::Pane;

pub mod tui;

const VAULT: &str = "codes.json";

#[derive(Default)]
struct OtpLifecycle {
    vault: OnceLock<PathBuf>,
}

impl AddonLifecycle for OtpLifecycle {
    fn set_data_root(&self, _: &DataRootId, path: &Path) -> Result<(), String> {
        let vault = path.join(VAULT);
        if self.vault.get_or_init(|| vault.clone()) != &vault {
            return Err("OTP data root changed during this run".into());
        }
        Ok(())
    }

    fn start(&self) -> Result<(), String> {
        Ok(())
    }

    fn lock(&self) {
        robotou_vault::Keyring::shared().hold();
    }
}

pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
    let lifecycle = Arc::new(OtpLifecycle::default());
    let owner = lifecycle.clone();
    let panel = ViewId::new("panel").unwrap();
    registry.register(AddonRegistration {
        descriptor: AddonDescriptor {
            id: AddonId::new("otp").unwrap(),
            title: "OTP",
            icon: "⚷",
            command_namespace: "otp",
            views: vec![ViewDescriptor {
                id: panel.clone(),
                factory: Arc::new(move |_| {
                    let pane: Box<dyn Pane> =
                        Box::new(tui::OtpPane::at(owner.vault.get().cloned()));
                    Box::new(pane)
                }),
            }],
            launchers: vec![LauncherDescriptor {
                id: LauncherId::new("otp").unwrap(),
                title: "OTP",
                description: "2FA codes: the OTP box (Ente-compatible vault)",
                command: "otp.open",
                slash: Some("otp"),
                layout: LauncherLayout {
                    panel: panel.clone(),
                    main: panel,
                    activate_command: None,
                },
                aliases: vec!["otp"],
            }],
            commands: vec![CommandDescriptor {
                id: "otp.lock",
                title: "2FA codes: lock the vault",
                args: None,
                slash: None,
                target: CommandTarget::AllViews,
                validator: None,
            }],
            keys: vec![],
            settings: vec![],
            data_roots: vec![DataRootDescriptor {
                id: DataRootId::new("private").unwrap(),
                directory: "otp",
                vault_file: Some(VAULT),
            }],
        },
        lifecycle,
    })
}
