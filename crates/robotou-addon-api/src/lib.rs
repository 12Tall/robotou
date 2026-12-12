//! Deliberately small contracts for bundled, trusted in-process add-ons.
//!
//! This crate describes registration and lifecycle only. It has no terminal, HTTP, vault, or
//! Mail types and is not a dynamic plug-in framework.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

macro_rules! string_id {
    ($name:ident, $what:literal) => {
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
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

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::new(value).map_err(serde::de::Error::custom)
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

/// Non-secret pane state stored in a host session. Unknown JSON values remain byte-exact.
///
/// The `state` value and values of future envelope fields are opaque bytes. The envelope object
/// itself is host-owned, so whitespace, field order, and field-name escaping may be normalized.
#[derive(Debug, Clone)]
pub struct AddonPaneRecord {
    pub pane: AddonPaneId,
    pub version: u32,
    pub state: Box<RawValue>,
    pub future: Vec<(String, Box<RawValue>)>,
}

impl Serialize for AddonPaneRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(3 + self.future.len()))?;
        map.serialize_entry("pane", &self.pane)?;
        map.serialize_entry("version", &self.version)?;
        map.serialize_entry("state", &self.state)?;
        for (name, value) in &self.future {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for AddonPaneRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RecordVisitor;
        impl<'de> Visitor<'de> for RecordVisitor {
            type Value = AddonPaneRecord;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an add-on pane record")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut pane = None;
                let mut version = None;
                let mut state = None;
                let mut future = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    match name.as_str() {
                        "pane" => {
                            if pane.is_some() {
                                return Err(serde::de::Error::duplicate_field("pane"));
                            }
                            pane = Some(map.next_value()?);
                        }
                        "version" => {
                            if version.is_some() {
                                return Err(serde::de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value()?);
                        }
                        "state" => {
                            if state.is_some() {
                                return Err(serde::de::Error::duplicate_field("state"));
                            }
                            state = Some(map.next_value()?);
                        }
                        _ => future.push((name, map.next_value()?)),
                    }
                }
                Ok(AddonPaneRecord {
                    pane: pane.ok_or_else(|| serde::de::Error::missing_field("pane"))?,
                    version: version.ok_or_else(|| serde::de::Error::missing_field("version"))?,
                    state: state.unwrap_or_else(|| {
                        RawValue::from_string("null".into()).expect("valid null JSON")
                    }),
                    future,
                })
            }
        }
        deserializer.deserialize_map(RecordVisitor)
    }
}

/// A launcher contribution. `title` and `description` are English localization source keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherDescriptor {
    pub id: LauncherId,
    pub view: ViewId,
    pub title: &'static str,
    pub description: &'static str,
    /// Host command used by menus, the palette and compatibility aliases.
    pub command: &'static str,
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

/// A generation-bound paused disable operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisableTicket {
    addon: AddonId,
    generation: u64,
    pub needs_user_decision: bool,
}

/// Lifecycle of one registered implementation. Calls are serialized by the composition root.
///
/// `prepare_disable` may pause new work. A cancelled preparation is followed by `resume_disable`.
/// A committed disable is always `lock` → `revoke` → `shutdown`: `lock` must synchronously stop
/// admission and clear private plaintext, `revoke` invalidates externally held capabilities, and
/// `shutdown` joins workers/releases resources. `lock_all` performs `lock` → `revoke` without
/// shutting the implementation down.
///
/// Disable preparation is reserved for Pass 03's single service owner. Pass 01 hosts may persist
/// an off choice for the next process start without invoking this live-disable protocol.
pub trait AddonLifecycle: Send + Sync {
    fn start(&self) -> Result<(), String>;
    fn poll_events(&self) -> Result<(), String> {
        Ok(())
    }
    fn prepare_disable(&self) -> Result<DisablePreparation, String> {
        Ok(DisablePreparation::Ready)
    }
    fn resume_disable(&self) {}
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
    #[error("add-on `{addon}` has duplicate launcher `{launcher}`")]
    DuplicateLauncher {
        addon: AddonId,
        launcher: LauncherId,
    },
    #[error("add-on `{addon}` has duplicate settings contribution `{settings}`")]
    DuplicateSettings {
        addon: AddonId,
        settings: SettingsId,
    },
    #[error("add-on `{addon}` command namespace must equal its ID, not `{namespace}`")]
    CommandNamespace { addon: AddonId, namespace: String },
    #[error("add-on `{0}` is not registered in this build")]
    Missing(AddonId),
    #[error("add-on `{0}` requires user action before it can be disabled")]
    DisableNeedsDecision(AddonId),
    #[error("stale disable decision for add-on `{0}`")]
    StaleDisable(AddonId),
    #[error("add-on `{addon}` failed: {message}")]
    Lifecycle { addon: AddonId, message: String },
}

#[derive(Debug, Default)]
struct EntryState {
    enabled: bool,
    started: bool,
    generation: u64,
    pending_disable: Option<u64>,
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
    desired: BTreeMap<AddonId, Enablement>,
}

impl Registry {
    pub fn register(&mut self, registration: AddonRegistration) -> Result<(), RegistryError> {
        let id = registration.descriptor.id.clone();
        if self.entries.contains_key(&id) {
            return Err(RegistryError::Duplicate(id));
        }
        if registration.descriptor.command_namespace != id.as_str() {
            return Err(RegistryError::CommandNamespace {
                addon: id,
                namespace: registration.descriptor.command_namespace.to_string(),
            });
        }
        let mut launchers = std::collections::BTreeSet::new();
        for launcher in &registration.descriptor.launchers {
            if !launchers.insert(launcher.id.clone()) {
                return Err(RegistryError::DuplicateLauncher {
                    addon: id,
                    launcher: launcher.id.clone(),
                });
            }
        }
        let mut settings = std::collections::BTreeSet::new();
        for contribution in &registration.descriptor.settings {
            if !settings.insert(contribution.id.clone()) {
                return Err(RegistryError::DuplicateSettings {
                    addon: id,
                    settings: contribution.id.clone(),
                });
            }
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
        if entry.state.enabled && entry.state.pending_disable.is_none() {
            self.desired
                .insert(id.clone(), Enablement { enabled: true });
            return Ok(());
        }
        if let Some(generation) = entry.state.pending_disable.take() {
            if generation == entry.state.generation {
                entry.registration.lifecycle.resume_disable();
            }
        }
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
        entry.state.generation = entry.state.generation.wrapping_add(1);
        self.desired
            .insert(id.clone(), Enablement { enabled: true });
        Ok(())
    }

    /// Pauses admission and returns a generation-bound decision ticket.
    pub fn prepare_disable(
        &mut self,
        id: &AddonId,
    ) -> Result<Option<DisableTicket>, RegistryError> {
        let entry = self
            .entries
            .get_mut(id)
            .ok_or_else(|| RegistryError::Missing(id.clone()))?;
        if !entry.state.enabled {
            self.desired
                .insert(id.clone(), Enablement { enabled: false });
            return Ok(None);
        }
        if entry.state.pending_disable.is_some() {
            return Err(RegistryError::StaleDisable(id.clone()));
        }
        let preparation = entry
            .registration
            .lifecycle
            .prepare_disable()
            .map_err(|message| RegistryError::Lifecycle {
                addon: id.clone(),
                message,
            })?;
        let generation = entry.state.generation;
        entry.state.pending_disable = Some(generation);
        Ok(Some(DisableTicket {
            addon: id.clone(),
            generation,
            needs_user_decision: preparation == DisablePreparation::NeedsUserDecision,
        }))
    }

    /// Cancels a paused disable, resuming only if the ticket still matches the running generation.
    pub fn cancel_disable(&mut self, ticket: DisableTicket) -> Result<(), RegistryError> {
        let entry = self
            .entries
            .get_mut(&ticket.addon)
            .ok_or_else(|| RegistryError::Missing(ticket.addon.clone()))?;
        if entry.state.pending_disable != Some(ticket.generation)
            || entry.state.generation != ticket.generation
        {
            return Err(RegistryError::StaleDisable(ticket.addon));
        }
        entry.state.pending_disable = None;
        entry.registration.lifecycle.resume_disable();
        entry.state.generation = entry.state.generation.wrapping_add(1);
        Ok(())
    }

    /// Commits a paused disable after generation revalidation.
    pub fn finish_disable(&mut self, ticket: DisableTicket) -> Result<(), RegistryError> {
        let entry = self
            .entries
            .get_mut(&ticket.addon)
            .ok_or_else(|| RegistryError::Missing(ticket.addon.clone()))?;
        if entry.state.pending_disable != Some(ticket.generation)
            || entry.state.generation != ticket.generation
        {
            return Err(RegistryError::StaleDisable(ticket.addon));
        }
        entry.registration.lifecycle.lock();
        entry.registration.lifecycle.revoke();
        entry.registration.lifecycle.shutdown();
        entry.state.enabled = false;
        entry.state.started = false;
        entry.state.pending_disable = None;
        entry.state.generation = entry.state.generation.wrapping_add(1);
        self.desired
            .insert(ticket.addon, Enablement { enabled: false });
        Ok(())
    }

    pub fn disable(&mut self, id: &AddonId, confirmed: bool) -> Result<(), RegistryError> {
        let Some(ticket) = self.prepare_disable(id)? else {
            return Ok(());
        };
        if ticket.needs_user_decision && !confirmed {
            self.cancel_disable(ticket)?;
            return Err(RegistryError::DisableNeedsDecision(id.clone()));
        }
        self.finish_disable(ticket)
    }

    pub fn is_enabled(&self, id: &AddonId) -> bool {
        self.entries
            .get(id)
            .is_some_and(|entry| entry.state.enabled)
    }

    /// Only explicit choices are persisted; availability and running state are separate.
    pub fn enablement(&self) -> BTreeMap<AddonId, Enablement> {
        self.desired.clone()
    }

    /// Records desired choices without changing running implementations.
    ///
    /// This supports restart-deferred disable until Pass 03 owns cancellable service handles.
    pub fn remember_enablement(&mut self, saved: &BTreeMap<AddonId, Enablement>) {
        self.desired = saved.clone();
    }

    pub fn restore_enablement(
        &mut self,
        saved: &BTreeMap<AddonId, Enablement>,
    ) -> Vec<(AddonId, RegistryError)> {
        self.desired = saved.clone();
        let mut errors = Vec::new();
        for (id, setting) in saved {
            let result = if setting.enabled {
                self.enable(id)
            } else if self.entries.contains_key(id) {
                self.disable(id, true)
            } else {
                Err(RegistryError::Missing(id.clone()))
            };
            if let Err(error) = result {
                errors.push((id.clone(), error));
            }
            // Lifecycle helpers also record choices; restore must retain the exact saved choice,
            // including unknown IDs and explicit false.
            self.desired.insert(id.clone(), *setting);
        }
        errors
    }

    pub fn lock_all(&mut self) {
        // Invalidate every outstanding decision before any callback can observe the global lock.
        for entry in self
            .entries
            .values_mut()
            .filter(|entry| entry.state.started)
        {
            entry.state.pending_disable = None;
            entry.state.generation = entry.state.generation.wrapping_add(1);
        }
        for entry in self.entries.values().filter(|entry| entry.state.started) {
            entry.registration.lifecycle.lock();
            entry.registration.lifecycle.revoke();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct FakeAddon {
        starts: AtomicUsize,
        stops: AtomicUsize,
        dirty: AtomicBool,
        calls: Mutex<Vec<&'static str>>,
    }

    impl AddonLifecycle for FakeAddon {
        fn start(&self) -> Result<(), String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn prepare_disable(&self) -> Result<DisablePreparation, String> {
            self.calls.lock().unwrap().push("prepare");
            Ok(if self.dirty.load(Ordering::SeqCst) {
                DisablePreparation::NeedsUserDecision
            } else {
                DisablePreparation::Ready
            })
        }

        fn resume_disable(&self) {
            self.calls.lock().unwrap().push("resume");
        }

        fn lock(&self) {
            self.calls.lock().unwrap().push("lock");
        }

        fn revoke(&self) {
            self.calls.lock().unwrap().push("revoke");
        }

        fn shutdown(&self) {
            self.calls.lock().unwrap().push("shutdown");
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
                        command: "fake.open",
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
        assert_eq!(
            *fake.calls.lock().unwrap(),
            ["prepare", "resume", "prepare", "lock", "revoke", "shutdown"]
        );

        let pane_json = r#"{"pane":{"addon":"fake","view":"main"},"version":1,"state": { "n":1e+02,"s":"\\u0061","b":2,"a":1 },"future": [ 3, 2, 1 ]}"#;
        let pane: AddonPaneRecord = serde_json::from_str(pane_json).unwrap();
        let encoded = serde_json::to_string(&pane).unwrap();
        assert!(encoded.contains(r#""state":{ "n":1e+02,"s":"\\u0061","b":2,"a":1 }"#));
        assert!(encoded.contains(r#""future":[ 3, 2, 1 ]"#));

        let saved = BTreeMap::from([(addon.clone(), Enablement { enabled: true })]);
        assert!(registry.restore_enablement(&saved).is_empty());
        assert!(registry.is_enabled(&addon));
        let disabled = BTreeMap::from([(addon.clone(), Enablement { enabled: false })]);
        assert!(registry.restore_enablement(&disabled).is_empty());
        assert!(!registry.is_enabled(&addon));
        assert_eq!(registry.enablement(), disabled);
    }

    #[test]
    fn unknown_enablement_survives_registry_output_and_false_is_distinct_from_unset() {
        let saved: BTreeMap<AddonId, Enablement> =
            toml::from_str("[unknown]\nenabled = true\n[disabled]\nenabled = false\n").unwrap();
        let mut registry = Registry::default();
        let errors = registry.restore_enablement(&saved);
        assert_eq!(errors.len(), 2);
        assert_eq!(registry.enablement(), saved);
        let encoded = toml::to_string(&registry.enablement()).unwrap();
        assert!(encoded.contains("[unknown]"));
        assert!(encoded.contains("[disabled]"));
        assert!(Registry::default().enablement().is_empty());
    }

    #[test]
    fn ids_validate_when_deserialized() {
        assert!(serde_json::from_str::<AddonId>(r#""valid-id""#).is_ok());
        for invalid in [r#"""#, r#""Upper""#, &format!(r#""{}""#, "a".repeat(65))] {
            assert!(serde_json::from_str::<AddonId>(invalid).is_err());
        }
        assert!(
            toml::from_str::<BTreeMap<AddonId, Enablement>>("[Upper]\nenabled = true\n").is_err()
        );
    }

    #[test]
    fn registration_rejects_duplicate_contributions_and_namespace_mismatch() {
        let registration = |namespace: &'static str, duplicate_launcher: bool| AddonRegistration {
            descriptor: AddonDescriptor {
                id: id("fake"),
                title: "Fake",
                icon: "F",
                command_namespace: namespace,
                launchers: vec![
                    LauncherDescriptor {
                        id: LauncherId::new("open").unwrap(),
                        view: ViewId::new("main").unwrap(),
                        title: "Fake",
                        description: "Open Fake",
                        command: "fake.open",
                    },
                    LauncherDescriptor {
                        id: LauncherId::new(if duplicate_launcher { "open" } else { "other" })
                            .unwrap(),
                        view: ViewId::new("other").unwrap(),
                        title: "Other",
                        description: "Open Other",
                        command: "fake.other",
                    },
                ],
                settings: Vec::new(),
            },
            lifecycle: Arc::new(FakeAddon::default()),
        };
        assert!(matches!(
            Registry::default().register(registration("wrong", false)),
            Err(RegistryError::CommandNamespace { .. })
        ));
        assert!(matches!(
            Registry::default().register(registration("fake", true)),
            Err(RegistryError::DuplicateLauncher { .. })
        ));

        let duplicate_settings = AddonRegistration {
            descriptor: AddonDescriptor {
                id: id("fake"),
                title: "Fake",
                icon: "F",
                command_namespace: "fake",
                launchers: Vec::new(),
                settings: vec![
                    SettingsContribution {
                        id: SettingsId::new("general").unwrap(),
                        title: "General",
                        view: ViewId::new("settings").unwrap(),
                    },
                    SettingsContribution {
                        id: SettingsId::new("general").unwrap(),
                        title: "Again",
                        view: ViewId::new("other").unwrap(),
                    },
                ],
            },
            lifecycle: Arc::new(FakeAddon::default()),
        };
        assert!(matches!(
            Registry::default().register(duplicate_settings),
            Err(RegistryError::DuplicateSettings { .. })
        ));
    }

    #[test]
    fn global_lock_invalidates_pending_disable_before_callbacks() {
        let fake = Arc::new(FakeAddon::default());
        let addon = id("fake");
        let mut registry = Registry::default();
        registry
            .register(AddonRegistration {
                descriptor: AddonDescriptor {
                    id: addon.clone(),
                    title: "Fake",
                    icon: "F",
                    command_namespace: "fake",
                    launchers: Vec::new(),
                    settings: Vec::new(),
                },
                lifecycle: fake.clone(),
            })
            .unwrap();
        registry.enable(&addon).unwrap();
        let cancel = registry.prepare_disable(&addon).unwrap().unwrap();
        registry.lock_all();
        assert_eq!(
            registry.cancel_disable(cancel),
            Err(RegistryError::StaleDisable(addon.clone()))
        );
        assert_eq!(*fake.calls.lock().unwrap(), ["prepare", "lock", "revoke"]);

        let finish = registry.prepare_disable(&addon).unwrap().unwrap();
        registry.lock_all();
        assert_eq!(
            registry.finish_disable(finish),
            Err(RegistryError::StaleDisable(addon))
        );
        assert_eq!(
            *fake.calls.lock().unwrap(),
            ["prepare", "lock", "revoke", "prepare", "lock", "revoke"]
        );
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stale_disable_ticket_cannot_cancel_a_new_pause() {
        let fake = Arc::new(FakeAddon::default());
        let addon = id("fake");
        let mut registry = Registry::default();
        registry
            .register(AddonRegistration {
                descriptor: AddonDescriptor {
                    id: addon.clone(),
                    title: "Fake",
                    icon: "F",
                    command_namespace: "fake",
                    launchers: Vec::new(),
                    settings: Vec::new(),
                },
                lifecycle: fake,
            })
            .unwrap();
        registry.enable(&addon).unwrap();
        let old = registry.prepare_disable(&addon).unwrap().unwrap();
        registry.cancel_disable(old.clone()).unwrap();
        let current = registry.prepare_disable(&addon).unwrap().unwrap();
        assert_eq!(
            registry.cancel_disable(old),
            Err(RegistryError::StaleDisable(addon.clone()))
        );
        registry.cancel_disable(current).unwrap();
    }
}
