//! Bundled add-on composition. Generic host code consumes only `robotou-addon-api` descriptors.

use std::sync::{Mutex, OnceLock};

use robotou_addon_api::Registry;
#[cfg(feature = "mail")]
use robotou_addon_api::{
    AddonDescriptor, AddonId, AddonLifecycle, AddonRegistration, LauncherDescriptor, LauncherId,
    SettingsContribution, SettingsId, ViewId,
};
#[cfg(feature = "mail")]
use robotou_core::t;

#[cfg(feature = "mail")]
#[derive(Default)]
struct ExistingMailLifecycle;

#[cfg(feature = "mail")]
impl AddonLifecycle for ExistingMailLifecycle {
    fn start(&self) -> Result<(), String> {
        // The existing panes still own workers during Pass 01. Pass 02 moves that implementation
        // behind this callback without changing this host-facing registration.
        Ok(())
    }
}

pub fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(bundled_registry()))
}

fn bundled_registry() -> Registry {
    #[cfg(feature = "mail")]
    {
        let mut registry = Registry::default();
        register_mail(&mut registry);
        registry
    }
    #[cfg(not(feature = "mail"))]
    {
        Registry::default()
    }
}

#[cfg(feature = "mail")]
fn register_mail(registry: &mut Registry) {
    // Register the localized confirmation vocabulary with the same composition seam. The settings
    // UI starts consuming these values in Pass 02 when Mail's form moves behind its descriptor.
    let _prompts = addon_prompts("Mail");
    let mail = AddonId::new("mail").expect("static add-on ID");
    registry
        .register(AddonRegistration {
            descriptor: AddonDescriptor {
                id: mail,
                title: "Mail",
                icon: "@",
                command_namespace: "mail",
                launchers: vec![LauncherDescriptor {
                    id: LauncherId::new("mail").expect("static launcher ID"),
                    view: ViewId::new("main").expect("static view ID"),
                    title: "Mail",
                    description: "Open Mail",
                }],
                settings: vec![SettingsContribution {
                    id: SettingsId::new("accounts").expect("static settings ID"),
                    title: "Mail settings",
                    view: ViewId::new("settings").expect("static view ID"),
                }],
            },
            lifecycle: std::sync::Arc::new(ExistingMailLifecycle),
        })
        .expect("Mail is registered once");

    if let Some(path) = crate::panes::mail::vault_path() {
        static MAIL_VAULT: OnceLock<robotou_vault::VaultRegistration> = OnceLock::new();
        let _ = MAIL_VAULT.set(robotou_vault::register_vault(path));
    }
}

#[cfg(feature = "mail")]
fn addon_prompts(name: &str) -> (String, String) {
    (
        t!("Enable add-on {name}?", name = name),
        t!("Disable add-on {name}?", name = name),
    )
}

#[cfg(all(test, feature = "mail"))]
mod tests {
    use super::*;

    #[test]
    fn bundled_mail_uses_generic_registry_descriptors() {
        let registry = registry().lock().unwrap();
        let mail = AddonId::new("mail").unwrap();
        let descriptor = registry.descriptor(&mail).unwrap();
        assert_eq!(descriptor.command_namespace, "mail");
        assert_eq!(descriptor.launchers[0].view.as_str(), "main");
        assert_eq!(descriptor.settings[0].view.as_str(), "settings");
    }
}
