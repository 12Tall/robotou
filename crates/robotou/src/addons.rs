//! Bundled add-on composition and the generic host-side enablement bridge.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

#[cfg(feature = "mail")]
use robotou_addon_api::{
    AddonDescriptor, AddonLifecycle, AddonRegistration, LauncherDescriptor, LauncherId,
    SettingsContribution, SettingsId,
};
use robotou_addon_api::{AddonId, Enablement, Registry, ViewId};
use robotou_core::t;

#[cfg(feature = "mail")]
#[derive(Default)]
struct ExistingMailLifecycle;

#[cfg(feature = "mail")]
impl AddonLifecycle for ExistingMailLifecycle {
    fn start(&self) -> Result<(), String> {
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
        #[cfg(test)]
        registry
            .enable(&AddonId::new("mail").expect("static add-on ID"))
            .expect("test Mail add-on starts");
        registry
    }
    #[cfg(not(feature = "mail"))]
    {
        Registry::default()
    }
}

#[cfg(feature = "mail")]
fn register_mail(registry: &mut Registry) {
    let _prompts = addon_prompts("Mail");
    let mail = AddonId::new("mail").expect("static add-on ID");
    registry
        .register(AddonRegistration {
            descriptor: AddonDescriptor {
                id: mail,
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

pub fn id(value: &str) -> Option<AddonId> {
    AddonId::new(value).ok()
}

#[cfg(test)]
thread_local! {
    static TEST_ENABLEMENT: std::cell::RefCell<BTreeMap<String, bool>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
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
        Ok(())
    }
    #[cfg(not(test))]
    {
        let id = AddonId::new(value).map_err(|error| error.to_string())?;
        let mut registry = registry()
            .lock()
            .map_err(|_| "add-on registry is unavailable")?;
        if enabled {
            registry.enable(&id).map_err(|error| error.to_string())
        } else {
            registry
                .disable(&id, true)
                .map_err(|error| error.to_string())
        }
    }
}

pub fn descriptors() -> Vec<robotou_addon_api::AddonDescriptor> {
    registry()
        .lock()
        .map(|registry| registry.descriptors().cloned().collect())
        .unwrap_or_default()
}

/// Applies explicit `[addons.<id>] enabled` choices. Missing choices default registered add-ons
/// off. Enabling is live; disabling is persisted but deliberately deferred until restart, when a
/// disabled implementation is never constructed. Pass 03 will own reliable live revocation.
pub fn configure(text: &str) -> Result<(), String> {
    let mut saved = enablement_from_toml(text)?;
    let ids: Vec<AddonId> = registry()
        .lock()
        .map_err(|_| "add-on registry is unavailable")?
        .descriptors()
        .map(|descriptor| descriptor.id.clone())
        .collect();
    for id in &ids {
        saved
            .entry(id.clone())
            .or_insert(Enablement { enabled: false });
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
    }
    Ok(())
}

pub fn enablement_from_toml(text: &str) -> Result<BTreeMap<AddonId, Enablement>, String> {
    let table: toml::Table = text.parse().map_err(|error| format!("{error}"))?;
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

fn explicit_choice(text: &str, addon: &str) -> Result<Option<bool>, String> {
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
        assert_eq!(descriptor.launchers[0].view.as_str(), "main");
        assert_eq!(descriptor.settings[0].view.as_str(), "settings");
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
