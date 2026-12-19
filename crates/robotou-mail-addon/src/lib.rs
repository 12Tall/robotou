//! Bundled Mail add-on: terminal UI, loopback Web UI, and Mail-scoped agent.

use std::path::Path;
use std::sync::Arc;

use robotou_addon_api::{
    AddonDescriptor, AddonId, AddonLifecycle, AddonRegistration, CommandDescriptor, CommandTarget,
    DataRootDescriptor, DataRootId, KeyContribution, LauncherDescriptor, LauncherId,
    LauncherLayout, Registry, SettingsContribution, SettingsId, ViewDescriptor, ViewId,
};
use robotou_core::Pane;

pub mod agent;
mod signature;
pub mod tui;
pub mod web;

#[derive(Default)]
struct MailLifecycle;

impl AddonLifecycle for MailLifecycle {
    fn set_data_root(&self, id: &DataRootId, _path: &Path) -> Result<(), String> {
        if id.as_str() == "private" {
            Ok(())
        } else {
            Err(format!("unknown Mail data root {id}"))
        }
    }

    fn start(&self) -> Result<(), String> {
        Ok(())
    }
}

fn view(value: &str) -> ViewId {
    ViewId::new(value).expect("static view ID")
}

fn launcher(value: &str) -> LauncherId {
    LauncherId::new(value).expect("static launcher ID")
}

/// Registers every host-visible Mail contribution with the generic add-on registry.
pub fn register(registry: &mut Registry) -> Result<(), robotou_addon_api::RegistryError> {
    let pane_factory = |panel: bool| {
        Arc::new(move |state: &serde_json::Value| {
            let pane: Box<dyn Pane> = if panel {
                Box::new(tui::MailPane::panel())
            } else {
                Box::new(tui::MailPane::from_state(state))
            };
            Box::new(pane) as Box<dyn std::any::Any>
        }) as robotou_addon_api::PaneFactory
    };
    let mail = launcher("mail");
    registry.register(AddonRegistration {
        descriptor: AddonDescriptor {
            id: AddonId::new("mail").expect("static add-on ID"),
            title: "Mail",
            icon: "✉",
            command_namespace: "mail",
            views: vec![
                ViewDescriptor {
                    id: view("panel"),
                    factory: pane_factory(true),
                },
                ViewDescriptor {
                    id: view("main"),
                    factory: pane_factory(false),
                },
            ],
            launchers: vec![LauncherDescriptor {
                id: mail.clone(),
                title: "Mail",
                description: "Open Mail",
                command: "mail.open",
                slash: Some("mail"),
                layout: LauncherLayout {
                    panel: view("panel"),
                    main: view("main"),
                    activate_command: None,
                },
                aliases: vec!["mail"],
            }],
            commands: vec![
                CommandDescriptor {
                    id: "mail.new",
                    title: "New email",
                    args: None,
                    slash: Some("mail new"),
                    target: CommandTarget::NewItem {
                        launcher: mail.clone(),
                    },
                    validator: None,
                },
                CommandDescriptor {
                    id: "panel.toggle_mail",
                    title: "Open or close the Mail box: accounts, folders and messages",
                    args: None,
                    slash: None,
                    target: CommandTarget::Launcher {
                        launcher: mail.clone(),
                        web_first: false,
                        toggle: true,
                    },
                    validator: None,
                },
                CommandDescriptor {
                    id: "mail.open_folder",
                    title: "Mail: open a folder in a tab: <account> <folder>",
                    args: None,
                    slash: None,
                    target: CommandTarget::MainView {
                        launcher: mail.clone(),
                        command: "mail.open_folder",
                    },
                    validator: Some(Arc::new(|args| {
                        tui::Go::parse("mail.open_folder", args)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    })),
                },
                CommandDescriptor {
                    id: "mail.open_message",
                    title: "Mail: open a message in a tab: <account> <folder> <uid>",
                    args: None,
                    slash: None,
                    target: CommandTarget::MainView {
                        launcher: mail.clone(),
                        command: "mail.open_message",
                    },
                    validator: Some(Arc::new(|args| {
                        tui::Go::parse("mail.open_message", args)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    })),
                },
                CommandDescriptor {
                    id: "mail.compose",
                    title: "Mail: write a new message: <account>",
                    args: None,
                    slash: None,
                    target: CommandTarget::MainView {
                        launcher: mail.clone(),
                        command: "mail.compose",
                    },
                    validator: Some(Arc::new(|args| {
                        tui::Go::parse("mail.compose", args)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    })),
                },
                CommandDescriptor {
                    id: "mail.add_account",
                    title: "Mail: add an account",
                    args: None,
                    slash: None,
                    target: CommandTarget::MainView {
                        launcher: mail.clone(),
                        command: "mail.add_account",
                    },
                    validator: Some(Arc::new(|args| {
                        tui::Go::parse("mail.add_account", args)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    })),
                },
                CommandDescriptor {
                    id: "mail.open_tui",
                    title: "Mail: open the terminal Mail box",
                    args: None,
                    slash: None,
                    target: CommandTarget::Launcher {
                        launcher: mail.clone(),
                        web_first: false,
                        toggle: false,
                    },
                    validator: None,
                },
                CommandDescriptor {
                    id: "mail.lock",
                    title: "Mail: lock the account vault",
                    args: None,
                    slash: None,
                    target: CommandTarget::AllViews,
                    validator: None,
                },
                CommandDescriptor {
                    id: "mail.web",
                    title: "Open Web Mail",
                    args: None,
                    slash: None,
                    target: CommandTarget::PanelAction {
                        launcher: mail.clone(),
                    },
                    validator: None,
                },
                CommandDescriptor {
                    id: "mail.web_opened",
                    title: "Mail opened in web window",
                    args: None,
                    slash: None,
                    target: CommandTarget::NoticeAndClose {
                        message: "Mail opened in web window",
                    },
                    validator: None,
                },
            ],
            keys: vec![KeyContribution {
                key: "alt+7",
                command: "panel.toggle_mail",
            }],
            settings: vec![SettingsContribution {
                id: SettingsId::new("accounts").expect("static settings ID"),
                title: "Open Mail settings",
                launcher: mail,
                command: "mail.add_account",
            }],
            data_roots: vec![DataRootDescriptor {
                id: DataRootId::new("private").expect("static data-root ID"),
                directory: "mail",
                vault_file: Some("accounts.json"),
            }],
        },
        lifecycle: Arc::new(MailLifecycle),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn production_factory_api_has_no_runtime_test_mode_or_fixture_constructors() {
        let api = include_str!("../../robotou-addon-api/src/lib.rs");
        assert!(!api.contains("FactoryMode"));
        assert!(
            api.contains("pub type PaneFactory = Arc<dyn Fn(&serde_json::Value) -> Box<dyn Any>")
        );

        let production = include_str!("lib.rs").split("#[cfg(test)]").next().unwrap();
        assert!(!production.contains("_for_test"));
    }
}
