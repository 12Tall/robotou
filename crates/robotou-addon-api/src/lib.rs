//! Deliberately small contracts for bundled, trusted in-process add-ons.
//!
//! This crate describes registration and lifecycle only. It has no terminal, HTTP, vault, or
//! Mail types and is not a dynamic plug-in framework.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

macro_rules! string_id {
    ($name:ident, $what:literal) => {
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
                let value = value.into();
                if valid_id(&value) {
                    Ok(Self(value))
                } else {
                    Err(IdError { what: $what, value })
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter
                    .debug_tuple(stringify!($name))
                    .field(&self.0)
                    .finish()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
        })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {what} `{value}`")]
pub struct IdError {
    what: &'static str,
    value: String,
}

string_id!(AddonId, "add-on ID");
string_id!(ViewId, "view ID");
string_id!(LauncherId, "launcher ID");
string_id!(SettingsId, "settings contribution ID");

/// Stable opaque identity of an add-on-owned pane.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AddonPaneId {
    pub addon: AddonId,
    pub view: ViewId,
}

/// Non-secret pane state stored in a host session. Unknown records remain round-trippable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AddonPaneRecord {
    pub pane: AddonPaneId,
    pub version: u32,
    #[serde(default)]
    pub state: Value,
}

/// A launcher contribution. `title` and `description` are English localization source keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherDescriptor {
    pub id: LauncherId,
    pub view: ViewId,
    pub title: &'static str,
    pub description: &'static str,
}

/// A page exposed from the host's Add-ons settings list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsContribution {
    pub id: SettingsId,
    pub title: &'static str,
    pub view: ViewId,
}

/// Add-on metadata and its host-visible contributions.
#[derive(Debug, Clone)]
pub struct AddonDescriptor {
    pub id: AddonId,
    pub title: &'static str,
    pub icon: &'static str,
    pub command_namespace: &'static str,
    pub launchers: Vec<LauncherDescriptor>,
    pub settings: Vec<SettingsContribution>,
}

/// A generic count or short status supplied by an add-on. The host does not derive its meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    pub addon: AddonId,
    pub text: Option<String>,
    pub count: Option<u64>,
}

pub trait BadgeSink: Send + Sync {
    fn set_badge(&self, badge: Badge);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisablePreparation {
    Ready,
    NeedsUserDecision,
}

/// Lifecycle of one registered implementation. Calls are serialized by the composition root.
pub trait AddonLifecycle: Send + Sync {
    fn start(&self) -> Result<(), String>;
    fn poll_events(&self) -> Result<(), String> {
        Ok(())
    }
    fn prepare_disable(&self) -> Result<DisablePreparation, String> {
        Ok(DisablePreparation::Ready)
    }
    fn lock(&self) {}
    fn revoke(&self) {}
    fn shutdown(&self) {}
}

#[derive(Clone)]
pub struct AddonRegistration {
    pub descriptor: AddonDescriptor,
    pub lifecycle: Arc<dyn AddonLifecycle>,
}

impl fmt::Debug for AddonRegistration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AddonRegistration")
            .field("descriptor", &self.descriptor)
            .field("lifecycle", &"<callback>")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enablement {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("add-on `{0}` is already registered")]
    Duplicate(AddonId),
    #[error("add-on `{0}` is not registered in this build")]
    Missing(AddonId),
    #[error("add-on `{0}` requires user action before it can be disabled")]
    DisableNeedsDecision(AddonId),
    #[error("add-on `{addon}` failed: {message}")]
    Lifecycle { addon: AddonId, message: String },
}

#[derive(Debug, Default)]
struct EntryState {
    enabled: bool,
    started: bool,
}

#[derive(Debug)]
struct Entry {
    registration: AddonRegistration,
    state: EntryState,
}

/// Process-local catalog and runtime enablement coordinator.
#[derive(Debug, Default)]
pub struct Registry {
    entries: BTreeMap<AddonId, Entry>,
}

impl Registry {
    pub fn register(&mut self, registration: AddonRegistration) -> Result<(), RegistryError> {
        let id = registration.descriptor.id.clone();
        if self.entries.contains_key(&id) {
            return Err(RegistryError::Duplicate(id));
        }
        self.entries.insert(
            id,
            Entry {
                registration,
                state: EntryState::default(),
            },
        );
        Ok(())
    }

    pub fn descriptors(&self) -> impl Iterator<Item = &AddonDescriptor> {
        self.entries
            .values()
            .map(|entry| &entry.registration.descriptor)
    }

    pub fn descriptor(&self, id: &AddonId) -> Option<&AddonDescriptor> {
        self.entries
            .get(id)
            .map(|entry| &entry.registration.descriptor)
    }

    pub fn enable(&mut self, id: &AddonId) -> Result<(), RegistryError> {
        let entry = self
            .entries
            .get_mut(id)
            .ok_or_else(|| RegistryError::Missing(id.clone()))?;
        if !entry.state.started {
            entry
                .registration
                .lifecycle
                .start()
                .map_err(|message| RegistryError::Lifecycle {
                    addon: id.clone(),
                    message,
                })?;
            entry.state.started = true;
        }
        entry.state.enabled = true;
        Ok(())
    }

    pub fn disable(&mut self, id: &AddonId, confirmed: bool) -> Result<(), RegistryError> {
        let entry = self
            .entries
            .get_mut(id)
            .ok_or_else(|| RegistryError::Missing(id.clone()))?;
        if !entry.state.enabled {
            return Ok(());
        }
        let preparation = entry
            .registration
            .lifecycle
            .prepare_disable()
            .map_err(|message| RegistryError::Lifecycle {
                addon: id.clone(),
                message,
            })?;
        if preparation == DisablePreparation::NeedsUserDecision && !confirmed {
            return Err(RegistryError::DisableNeedsDecision(id.clone()));
        }
        entry.registration.lifecycle.revoke();
        entry.registration.lifecycle.shutdown();
        entry.state.enabled = false;
        entry.state.started = false;
        Ok(())
    }

    pub fn is_enabled(&self, id: &AddonId) -> bool {
        self.entries
            .get(id)
            .is_some_and(|entry| entry.state.enabled)
    }

    /// Only explicit runtime choices are persisted; implementation-private settings stay private.
    pub fn enablement(&self) -> BTreeMap<AddonId, Enablement> {
        self.entries
            .iter()
            .map(|(id, entry)| {
                (
                    id.clone(),
                    Enablement {
                        enabled: entry.state.enabled,
                    },
                )
            })
            .collect()
    }

    pub fn restore_enablement(
        &mut self,
        saved: &BTreeMap<AddonId, Enablement>,
    ) -> Vec<(AddonId, RegistryError)> {
        let mut errors = Vec::new();
        for (id, setting) in saved {
            if setting.enabled {
                if let Err(error) = self.enable(id) {
                    errors.push((id.clone(), error));
                }
            }
        }
        errors
    }

    pub fn lock_all(&self) {
        for entry in self.entries.values().filter(|entry| entry.state.started) {
            entry.registration.lifecycle.lock();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    #[derive(Default)]
    struct FakeAddon {
        starts: AtomicUsize,
        stops: AtomicUsize,
        dirty: AtomicBool,
    }

    impl AddonLifecycle for FakeAddon {
        fn start(&self) -> Result<(), String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn prepare_disable(&self) -> Result<DisablePreparation, String> {
            Ok(if self.dirty.load(Ordering::SeqCst) {
                DisablePreparation::NeedsUserDecision
            } else {
                DisablePreparation::Ready
            })
        }

        fn shutdown(&self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn id(value: &str) -> AddonId {
        AddonId::new(value).unwrap()
    }

    #[test]
    fn fake_addon_registers_contributions_disables_and_restores_without_mail() {
        let fake = Arc::new(FakeAddon::default());
        let addon = id("fake");
        let mut registry = Registry::default();
        registry
            .register(AddonRegistration {
                descriptor: AddonDescriptor {
                    id: addon.clone(),
                    title: "Fake add-on",
                    icon: "F",
                    command_namespace: "fake",
                    launchers: vec![LauncherDescriptor {
                        id: LauncherId::new("open").unwrap(),
                        view: ViewId::new("main").unwrap(),
                        title: "Fake",
                        description: "Open Fake",
                    }],
                    settings: vec![SettingsContribution {
                        id: SettingsId::new("general").unwrap(),
                        title: "Fake settings",
                        view: ViewId::new("settings").unwrap(),
                    }],
                },
                lifecycle: fake.clone(),
            })
            .unwrap();

        assert_eq!(registry.descriptor(&addon).unwrap().launchers.len(), 1);
        assert_eq!(registry.descriptor(&addon).unwrap().settings.len(), 1);
        registry.enable(&addon).unwrap();
        fake.dirty.store(true, Ordering::SeqCst);
        assert_eq!(
            registry.disable(&addon, false),
            Err(RegistryError::DisableNeedsDecision(addon.clone()))
        );
        registry.disable(&addon, true).unwrap();
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);

        let pane = AddonPaneRecord {
            pane: AddonPaneId {
                addon: addon.clone(),
                view: ViewId::new("main").unwrap(),
            },
            version: 1,
            state: serde_json::json!({"cursor": 7}),
        };
        let encoded = serde_json::to_string(&pane).unwrap();
        assert_eq!(
            serde_json::from_str::<AddonPaneRecord>(&encoded).unwrap(),
            pane
        );

        let saved = BTreeMap::from([(addon.clone(), Enablement { enabled: true })]);
        assert!(registry.restore_enablement(&saved).is_empty());
        assert!(registry.is_enabled(&addon));
    }

    #[test]
    fn unknown_enablement_survives_parse_and_reports_missing_implementation() {
        let saved: BTreeMap<AddonId, Enablement> =
            toml::from_str("[unknown]\nenabled = true\n").unwrap();
        let mut registry = Registry::default();
        let errors = registry.restore_enablement(&saved);
        assert!(matches!(
            errors.as_slice(),
            [(_, RegistryError::Missing(_))]
        ));
        assert!(toml::to_string(&saved).unwrap().contains("[unknown]"));
    }
}
