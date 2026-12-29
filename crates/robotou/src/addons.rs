//! Bundled add-on composition and the generic host-side enablement bridge.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use robotou_addon_api::{
    AddonId, CommandDescriptor, Enablement, LauncherDescriptor, Registry, ViewId,
};
use robotou_core::t;

pub fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(bundled_registry()))
}

fn bundled_registry() -> Registry {
    let mut registry = Registry::default();
    crate::personal::register::<crate::todo::Tasks>(&mut registry);
    robotou_quark_addon::register(&mut registry).expect("Quark is registered once");
    robotou_otp_addon::register(&mut registry).expect("OTP is registered once");
    #[cfg(feature = "mail")]
    robotou_core::graphics::register_body_renderer(crate::preview::mail_body);
    #[cfg(feature = "mail")]
    robotou_mail_addon::register(&mut registry).expect("Mail is registered once");
    crate::personal::register::<crate::calendar::Calendar>(&mut registry);
    crate::memo::register(&mut registry);
    crate::contacts::register(&mut registry);
    if let Some(base) = robotou_core::config::data_dir() {
        registry.set_data_root_base(base);
    }
    sync_vault_registrations(&registry);
    registry
}

fn vault_registrations() -> &'static Mutex<
    BTreeMap<(AddonId, robotou_addon_api::DataRootId), robotou_vault::VaultRegistration>,
> {
    static VAULTS: OnceLock<
        Mutex<BTreeMap<(AddonId, robotou_addon_api::DataRootId), robotou_vault::VaultRegistration>>,
    > = OnceLock::new();
    VAULTS.get_or_init(Mutex::default)
}

fn sync_vault_registrations(registry: &Registry) {
    let wanted: BTreeMap<_, _> = registry
        .allocated_data_roots()
        .into_iter()
        .filter_map(|root| root.vault.map(|vault| ((root.addon, root.id), vault)))
        .collect();
    let mut registrations = vault_registrations()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    registrations.retain(|key, _| wanted.contains_key(key));
    for (key, path) in wanted {
        registrations
            .entry(key)
            .or_insert_with(|| robotou_vault::register_vault(path));
    }
}

pub fn id(value: &str) -> Option<AddonId> {
    AddonId::new(value).ok()
}

#[cfg(test)]
thread_local! {
    static TEST_ENABLEMENT: std::cell::RefCell<BTreeMap<String, bool>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

#[cfg(test)]
pub fn enable_test_defaults() {
    let ids: Vec<String> = descriptors()
        .into_iter()
        .map(|descriptor| descriptor.id.to_string())
        .collect();
    for id in ids {
        let chosen = TEST_ENABLEMENT.with(|saved| saved.borrow().contains_key(&id));
        if !chosen {
            // Preserve legacy fixtures for OTP and Mail. New planners are opt-in,
            // just as on a fresh profile; never poll a real calendar in app tests.
            set_runtime_enabled(
                &id,
                !matches!(
                    id.as_str(),
                    "todo" | "calendar" | "memo" | "contacts" | "quark"
                ),
            )
            .expect("test add-on defaults");
        }
    }
}

pub fn is_enabled(value: &str) -> bool {
    #[cfg(test)]
    if let Some(enabled) = TEST_ENABLEMENT.with(|saved| saved.borrow().get(value).copied()) {
        return enabled;
    }
    let Some(id) = id(value) else {
        return false;
    };
    registry()
        .lock()
        .is_ok_and(|registry| registry.is_enabled(&id))
}

pub fn set_runtime_enabled(value: &str, enabled: bool) -> Result<(), String> {
    AddonId::new(value).map_err(|error| error.to_string())?;
    #[cfg(test)]
    {
        TEST_ENABLEMENT.with(|saved| {
            saved.borrow_mut().insert(value.to_string(), enabled);
        });
        if enabled {
            let id = AddonId::new(value).map_err(|error| error.to_string())?;
            let mut registry = registry()
                .lock()
                .map_err(|_| "add-on registry is unavailable")?;
            registry.enable(&id).map_err(|error| error.to_string())?;
            sync_vault_registrations(&registry);
        }
        Ok(())
    }
    #[cfg(not(test))]
    {
        let id = AddonId::new(value).map_err(|error| error.to_string())?;
        let mut registry = registry()
            .lock()
            .map_err(|_| "add-on registry is unavailable")?;
        let result = if enabled {
            registry.enable(&id)
        } else {
            registry.disable(&id, true)
        };
        result.map_err(|error| error.to_string())?;
        sync_vault_registrations(&registry);
        Ok(())
    }
}

pub fn launcher(addon: &str, launcher: &str) -> Option<LauncherDescriptor> {
    let addon = id(addon)?;
    registry()
        .lock()
        .ok()?
        .descriptor(&addon)?
        .launchers
        .iter()
        .find(|item| item.id.as_str() == launcher)
        .cloned()
}

pub fn launcher_panel_kind(alias: &str) -> Option<robotou_core::PaneKind> {
    if let Some((addon, launcher)) = launcher_for_alias(alias) {
        return Some(robotou_core::PaneKind::Addon {
            addon,
            view: launcher.layout.panel,
        });
    }
    (alias == "mail").then(|| mail_kind("panel"))
}

pub fn launcher_chrome(alias: &str) -> Option<(&'static str, &'static str)> {
    registry()
        .lock()
        .ok()?
        .descriptors()
        .find_map(|descriptor| {
            descriptor
                .launchers
                .iter()
                .any(|launcher| launcher.aliases.contains(&alias))
                .then_some((descriptor.icon, descriptor.title))
        })
}

pub fn launcher_for_alias(alias: &str) -> Option<(AddonId, LauncherDescriptor)> {
    registry()
        .lock()
        .ok()?
        .descriptors()
        .find_map(|descriptor| {
            descriptor
                .launchers
                .iter()
                .find(|launcher| launcher.aliases.contains(&alias))
                .cloned()
                .map(|launcher| (descriptor.id.clone(), launcher))
        })
}

/// Compatibility aliases retained even when the bundled implementation is absent.
pub fn unavailable_command(id: &str) -> Option<(&'static str, &'static str)> {
    let mail = AddonId::new("mail").ok()?;
    if registry().lock().ok()?.descriptor(&mail).is_some() {
        return None;
    }
    matches!(
        id,
        "panel.toggle_mail"
            | "mail.open"
            | "mail.open_tui"
            | "mail.lock"
            | "mail.open_folder"
            | "mail.open_message"
            | "mail.compose"
            | "mail.add_account"
    )
    .then_some(("mail", "mail"))
}

pub fn unavailable_alias(alias: &str) -> Option<(&'static str, &'static str)> {
    (alias == "mail" && launcher_for_alias(alias).is_none()).then_some(("mail", "mail"))
}

pub fn apply_default_keys(keymap: &mut robotou_core::keymap::Keymap) {
    let mut keys: Vec<(&str, &str)> = descriptors()
        .iter()
        .flat_map(|descriptor| descriptor.keys.iter().map(|key| (key.key, key.command)))
        .collect();
    if launcher_for_alias("mail").is_none() {
        keys.push(("alt+7", "panel.toggle_mail"));
    }
    for (key, command) in keys {
        let Ok(_) = robotou_core::keymap::Chord::parse(key) else {
            tracing::warn!("invalid add-on default key {key}");
            continue;
        };
        if let Err(error) = keymap.push_parsed(key, command, None) {
            tracing::warn!("invalid add-on default key {key}: {error}");
        }
    }
}

pub fn compatibility_command_specs() -> Vec<robotou_core::CommandSpec> {
    if launcher_for_alias("mail").is_some() {
        return Vec::new();
    }
    vec![
        robotou_core::CommandSpec::new(
            "panel.toggle_mail",
            "Open or close the Mail box: accounts, folders and messages",
        ),
        robotou_core::CommandSpec::new(
            "mail.open_folder",
            "Mail: open a folder in a tab: <account> <folder>",
        ),
        robotou_core::CommandSpec::new(
            "mail.open_message",
            "Mail: open a message in a tab: <account> <folder> <uid>",
        ),
        robotou_core::CommandSpec::new("mail.compose", "Mail: write a new message: <account>"),
        robotou_core::CommandSpec::new("mail.add_account", "Mail: add an account"),
        robotou_core::CommandSpec::new("mail.open", "Open Mail").slash("mail"),
        robotou_core::CommandSpec::new("mail.open_tui", "Mail: open the terminal Mail box"),
        robotou_core::CommandSpec::new("mail.lock", "Mail: lock the account vault"),
    ]
}

pub(crate) fn command_visible(id: &str) -> bool {
    match id {
        "drive.quark" => is_enabled("quark"),
        "remote.usb" | "remote.usb.list" => usb_enabled(),
        _ => true,
    }
}

pub fn command(id: &str) -> Option<(AddonId, CommandDescriptor)> {
    registry()
        .lock()
        .ok()?
        .descriptors()
        .find_map(|descriptor| {
            descriptor
                .commands
                .iter()
                .find(|command| command.id == id)
                .cloned()
                .map(|command| (descriptor.id.clone(), command))
        })
}

pub fn settings(
    addon: &str,
    contribution: &str,
) -> Option<robotou_addon_api::SettingsContribution> {
    let addon = id(addon)?;
    registry()
        .lock()
        .ok()?
        .descriptor(&addon)?
        .settings
        .iter()
        .find(|item| item.id.as_str() == contribution)
        .cloned()
}

#[cfg(all(test, feature = "mail"))]
fn test_pane(
    addon: &AddonId,
    view: &ViewId,
    state: &serde_json::Value,
) -> Option<Box<dyn robotou_core::Pane>> {
    if addon.as_str() != "mail" {
        return None;
    }
    match view.as_str() {
        "panel" => Some(Box::new(robotou_mail_addon::tui::MailPane::panel_for_test())),
        "main" => Some(Box::new(
            robotou_mail_addon::tui::MailPane::from_state_for_test(state),
        )),
        _ => None,
    }
}

pub fn make_pane(
    addon: &AddonId,
    view: &ViewId,
    state: &serde_json::Value,
) -> Option<Box<dyn robotou_core::Pane>> {
    #[cfg(all(test, feature = "mail"))]
    if let Some(pane) = test_pane(addon, view, state) {
        return Some(pane);
    }

    let factory = registry()
        .lock()
        .ok()?
        .descriptor(addon)?
        .views
        .iter()
        .find(|item| &item.id == view)?
        .factory
        .clone();
    factory(state)
        .downcast::<Box<dyn robotou_core::Pane>>()
        .ok()
        .map(|pane| *pane)
}

pub fn descriptors() -> Vec<robotou_addon_api::AddonDescriptor> {
    registry()
        .lock()
        .map(|registry| registry.descriptors().cloned().collect())
        .unwrap_or_default()
}

/// Only OTP is on by default. A stored drive or device is not an opt-in.
pub fn default_enabled(id: &str) -> bool {
    id == "otp"
}

// All workspaces in one UI share the profile. USB is a host feature, not a plug-in.
thread_local! {
    static QUARK_WORKSPACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static USB_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn quark_workspace_enabled() -> bool {
    QUARK_WORKSPACE.get()
}

pub(crate) fn usb_enabled() -> bool {
    USB_ENABLED.get()
}

pub(crate) fn usb_configured(table: &toml::Table) -> bool {
    table
        .get("advanced")
        .and_then(|section| section.get("usb_mapping"))
        .and_then(toml::Value::as_bool)
        == Some(true)
}

/// Apply enables. Live OTP revocation needs the owning App to drop its pane first.
/// Mail remains restart-deferred to protect running services and unsaved drafts.
pub fn configure(text: &str) -> Result<(), String> {
    let table: toml::Table = text.parse().map_err(|error| format!("{error}"))?;
    let mut saved = enablement(&table)?;
    let auto = table
        .get("addons")
        .and_then(|v| v.get("quark"))
        .and_then(|v| v.get("auto_mount"))
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| "addons.quark.auto_mount must be a boolean".to_owned())
        })
        .transpose()?
        .unwrap_or(false);
    QUARK_WORKSPACE.set(auto);
    USB_ENABLED.set(usb_configured(&table));
    let ids: Vec<AddonId> = registry()
        .lock()
        .map_err(|_| "add-on registry is unavailable")?
        .descriptors()
        .map(|descriptor| descriptor.id.clone())
        .collect();
    for id in &ids {
        saved.entry(id.clone()).or_insert(Enablement {
            enabled: default_enabled(id.as_str()),
        });
    }
    #[cfg(test)]
    for id in ids {
        if saved.get(&id).is_some_and(|setting| setting.enabled) && !is_enabled(id.as_str()) {
            set_runtime_enabled(id.as_str(), true)?;
        }
    }
    #[cfg(not(test))]
    {
        let mut registry = registry()
            .lock()
            .map_err(|_| "add-on registry is unavailable")?;
        registry.remember_enablement(&saved);
        for id in ids {
            if saved.get(&id).is_some_and(|setting| setting.enabled) && !registry.is_enabled(&id) {
                registry.enable(&id).map_err(|error| error.to_string())?;
            }
        }
        registry.remember_enablement(&saved);
        sync_vault_registrations(&registry);
    }
    Ok(())
}

pub fn enablement_from_toml(text: &str) -> Result<BTreeMap<AddonId, Enablement>, String> {
    let table: toml::Table = text.parse().map_err(|error| format!("{error}"))?;
    enablement(&table)
}

fn enablement(table: &toml::Table) -> Result<BTreeMap<AddonId, Enablement>, String> {
    let Some(addons) = table.get("addons") else {
        return Ok(BTreeMap::new());
    };
    let addons = addons
        .as_table()
        .ok_or_else(|| "invalid add-on settings: addons is not a table".to_string())?;
    let mut saved = BTreeMap::new();
    for (name, value) in addons {
        let entry = value
            .as_table()
            .ok_or_else(|| format!("invalid add-on settings: addons.{name} is not a table"))?;
        let Some(enabled) = entry.get("enabled") else {
            continue;
        };
        let enabled = enabled.as_bool().ok_or_else(|| {
            format!("invalid add-on settings: addons.{name}.enabled is not a boolean")
        })?;
        let id = AddonId::new(name).map_err(|error| format!("invalid add-on settings: {error}"))?;
        saved.insert(id, Enablement { enabled });
    }
    Ok(saved)
}

pub(crate) fn explicit_choice(text: &str, addon: &str) -> Result<Option<bool>, String> {
    let table: toml::Table = text.parse().map_err(|error| format!("{error}"))?;
    let Some(addons) = table.get("addons") else {
        return Ok(None);
    };
    let addons = addons
        .as_table()
        .ok_or_else(|| "invalid add-on settings: addons is not a table".to_string())?;
    let Some(entry) = addons.get(addon) else {
        return Ok(None);
    };
    let entry = entry
        .as_table()
        .ok_or_else(|| format!("invalid add-on settings: addons.{addon} is not a table"))?;
    entry
        .get("enabled")
        .map(|enabled| {
            enabled.as_bool().ok_or_else(|| {
                format!("invalid add-on settings: addons.{addon}.enabled is not a boolean")
            })
        })
        .transpose()
}

#[cfg(all(test, feature = "mail"))]
pub fn has_explicit(text: &str, addon: &str) -> bool {
    explicit_choice(text, addon).ok().flatten().is_some()
}

const MAIL_MIGRATION_KEY: &str = "mail_addon_enablement";

pub fn legacy_mail_migration_done(text: &str) -> Result<bool, String> {
    let table: toml::Table = text.parse().map_err(|error| format!("{error}"))?;
    let Some(migrations) = table.get("migrations") else {
        return Ok(false);
    };
    let migrations = migrations
        .as_table()
        .ok_or_else(|| "migrations in config.toml is not a table".to_string())?;
    let Some(done) = migrations.get(MAIL_MIGRATION_KEY) else {
        return Ok(false);
    };
    done.as_bool()
        .ok_or_else(|| format!("migrations.{MAIL_MIGRATION_KEY} in config.toml is not a boolean"))
}

/// Every profile makes this compatibility decision once. Profiles that already existed enable
/// Mail when there is no explicit choice; new profiles record the marker and keep Mail unset.
/// `None` means a profile path could not be checked, so no implicit decision is made.
fn migrate_legacy_mail_decision(
    text: &str,
    profile_existed: Option<bool>,
) -> Result<String, String> {
    // Validate every add-on entry before deciding. An invalid unrelated entry must not turn a
    // parse failure into permission to alter Mail.
    enablement_from_toml(text)?;
    if legacy_mail_migration_done(text)? {
        return Ok(text.to_string());
    }
    let choice = explicit_choice(text, "mail")?;
    if profile_existed.is_none() && choice.is_none() {
        return Ok(text.to_string());
    }
    let mut document: toml_edit::DocumentMut = text.parse().map_err(|error| format!("{error}"))?;
    if profile_existed == Some(true) && choice.is_none() {
        let addons = document
            .entry("addons")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_mut()
            .ok_or_else(|| "addons in config.toml is not a table".to_string())?;
        let mail = addons
            .entry("mail")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_mut()
            .ok_or_else(|| "addons.mail in config.toml is not a table".to_string())?;
        mail["enabled"] = toml_edit::value(true);
    }
    let migrations = document
        .entry("migrations")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| "migrations in config.toml is not a table".to_string())?;
    migrations[MAIL_MIGRATION_KEY] = toml_edit::value(true);
    Ok(document.to_string())
}

#[cfg(all(test, feature = "mail"))]
pub fn migrate_legacy_mail(text: &str, evidence: bool) -> Result<String, String> {
    migrate_legacy_mail_decision(text, Some(evidence))
}

pub fn set_enablement_in_text(text: &str, addon: &str, enabled: bool) -> Result<String, String> {
    AddonId::new(addon).map_err(|error| error.to_string())?;
    let mut document: toml_edit::DocumentMut = text.parse().map_err(|error| format!("{error}"))?;
    let addons = document
        .entry("addons")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| "addons in config.toml is not a table".to_string())?;
    let entry = addons
        .entry(addon)
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| format!("addons.{addon} in config.toml is not a table"))?;
    entry["enabled"] = toml_edit::value(enabled);
    Ok(document.to_string())
}

fn edit_config_in(
    dir: &std::path::Path,
    edit: impl FnOnce(&str) -> Result<String, String>,
    before_save: impl FnOnce(),
) -> Result<String, String> {
    let (mut document, text) = crate::panes::settings::storage::Document::load(
        dir,
        crate::panes::settings::storage::FileKind::Config,
    )
    .map_err(|error| error.to_string())?;
    let updated = edit(&text)?;
    if updated != text {
        before_save();
        document.save(&updated).map_err(|error| error.to_string())?;
    }
    Ok(updated)
}

fn config_dir() -> Result<std::path::PathBuf, String> {
    robotou_core::config::config_dir()
        .ok_or_else(|| t!("user configuration directory is unavailable"))
}

fn migrate_legacy_mail_config_in(
    dir: &std::path::Path,
    check_profile: impl FnOnce(bool) -> Option<bool>,
    before_save: impl FnOnce(),
) -> Result<String, String> {
    let (mut document, text) = crate::panes::settings::storage::Document::load(
        dir,
        crate::panes::settings::storage::FileKind::Config,
    )
    .map_err(|error| error.to_string())?;
    // Validate and inspect the config before touching any profile data path. A marker or explicit
    // choice makes this a no-op on every later startup and workspace switch.
    enablement_from_toml(&text)?;
    if legacy_mail_migration_done(&text)? || explicit_choice(&text, "mail")?.is_some() {
        return Ok(text);
    }
    let profile_existed = check_profile(!document.missing());
    let updated = migrate_legacy_mail_decision(&text, profile_existed)?;
    if updated != text {
        before_save();
        document.save(&updated).map_err(|error| error.to_string())?;
    }
    Ok(updated)
}

pub fn legacy_profile_existed(config_exists: bool) -> Option<bool> {
    if config_exists {
        return Some(true);
    }
    let data_dir = robotou_core::config::data_dir()?;
    let vault = registry()
        .lock()
        .ok()
        .and_then(|registry| {
            registry
                .descriptors()
                .find(|descriptor| descriptor.id.as_str() == "mail")
                .and_then(|descriptor| {
                    descriptor.data_roots.iter().find_map(|root| {
                        root.vault_file
                            .map(|file| data_dir.join(root.directory).join(file))
                    })
                })
        })
        .unwrap_or_else(|| data_dir.join("mail").join("accounts.json"));
    match vault.try_exists() {
        Ok(true) => return Some(true),
        Ok(false) => {}
        Err(_) => return None,
    }
    let sessions = data_dir.join("sessions");
    match sessions.try_exists() {
        Ok(false) => return Some(false),
        Ok(true) => {}
        Err(_) => return None,
    }
    for entry in std::fs::read_dir(sessions).ok()? {
        let entry = entry.ok()?;
        if entry.path().extension().and_then(|value| value.to_str()) == Some("json") {
            return Some(true);
        }
    }
    Some(false)
}

pub fn migrate_legacy_mail_config(
    check_profile: impl FnOnce(bool) -> Option<bool>,
) -> Result<String, String> {
    migrate_legacy_mail_config_in(&config_dir()?, check_profile, || {})
}

fn persist_enablement_in(
    dir: &std::path::Path,
    addon: &str,
    enabled: bool,
    before_save: impl FnOnce(),
) -> Result<(), String> {
    edit_config_in(
        dir,
        |text| set_enablement_in_text(text, addon, enabled),
        before_save,
    )
    .map(|_| ())
}

pub fn persist_enablement(addon: &str, enabled: bool) -> Result<(), String> {
    persist_enablement_in(&config_dir()?, addon, enabled, || {})
}

pub fn mail_kind(view: &str) -> robotou_core::PaneKind {
    robotou_core::PaneKind::Addon {
        addon: AddonId::new("mail").expect("static add-on ID"),
        view: ViewId::new(view).expect("static view ID"),
    }
}

pub fn canonical_kind(kind: robotou_core::PaneKind) -> robotou_core::PaneKind {
    match kind {
        robotou_core::PaneKind::Otp => robotou_core::PaneKind::Addon {
            addon: AddonId::new("otp").expect("static add-on ID"),
            view: ViewId::new("panel").expect("static view ID"),
        },
        robotou_core::PaneKind::Mail => mail_kind("main"),
        robotou_core::PaneKind::MailPanel => mail_kind("panel"),
        other => other,
    }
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
        assert_eq!(descriptor.launchers[0].layout.main.as_str(), "main");
        assert_eq!(descriptor.settings[0].id.as_str(), "accounts");
    }

    #[test]
    fn explicit_disable_wins_and_legacy_migration_is_idempotent() {
        let disabled = "[addons.mail]\nenabled = false\n";
        let marked = migrate_legacy_mail(disabled, true).unwrap();
        assert!(marked.contains("enabled = false"));
        assert!(legacy_mail_migration_done(&marked).unwrap());
        let migrated = migrate_legacy_mail("# existing profile\n", true).unwrap();
        assert!(migrated.contains("[addons.mail]\nenabled = true"));
        assert_eq!(migrate_legacy_mail(&migrated, true).unwrap(), migrated);
        let new_profile = migrate_legacy_mail("# new profile\n", false).unwrap();
        assert!(legacy_mail_migration_done(&new_profile).unwrap());
        assert!(!has_explicit(&new_profile, "mail"));
    }

    #[test]
    fn empty_addon_tables_are_unset_and_invalid_entries_never_authorize_migration() {
        let reset = "[addons.mail]\n";
        assert!(enablement_from_toml(reset).unwrap().is_empty());
        assert!(!has_explicit(reset, "mail"));

        let empty_other = "[addons.mail]\nenabled = false\n[addons.future]\n";
        let parsed = enablement_from_toml(empty_other).unwrap();
        assert!(!parsed[&AddonId::new("mail").unwrap()].enabled);
        let marked = migrate_legacy_mail(empty_other, true).unwrap();
        assert!(marked.contains("enabled = false"));

        let malformed = "[addons.mail]\nenabled = false\n[addons.future]\nenabled = 'perhaps'\n";
        assert!(enablement_from_toml(malformed).is_err());
        assert!(migrate_legacy_mail(malformed, true).is_err());
    }

    #[test]
    fn finalized_or_explicit_mail_choice_never_checks_profile_paths() {
        for text in [
            "[migrations]\nmail_addon_enablement = true\n",
            "[addons.mail]\nenabled = false\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.toml"), text).unwrap();
            let checked = std::cell::Cell::new(false);
            let result = migrate_legacy_mail_config_in(
                dir.path(),
                |_| {
                    checked.set(true);
                    Some(true)
                },
                || {},
            )
            .unwrap();
            assert_eq!(result, text);
            assert!(!checked.get(), "profile paths were checked for {text:?}");
        }
    }

    #[test]
    fn inconclusive_profile_check_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let result = migrate_legacy_mail_config_in(dir.path(), |_| None, || {}).unwrap();
        assert!(result.is_empty());
        assert!(!dir.path().join("config.toml").exists());
    }

    #[test]
    fn enablement_and_migration_reject_an_intervening_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# original\n").unwrap();
        let result = persist_enablement_in(dir.path(), "mail", true, || {
            std::fs::write(&path, "# concurrent enablement writer\n").unwrap();
        });
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# concurrent enablement writer\n"
        );

        std::fs::write(&path, "# original migration\n").unwrap();
        let result = migrate_legacy_mail_config_in(
            dir.path(),
            |_| Some(true),
            || {
                std::fs::write(&path, "# concurrent migration writer\n").unwrap();
            },
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "# concurrent migration writer\n"
        );
    }
}
