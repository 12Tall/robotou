//! Process-local discovery of sibling vault files.
//!
//! Registrations are capabilities supplied by the composition root. The vault coordinator does
//! not know whether a path belongs to OTP, Mail, or a future bundled add-on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

static GENERATION: AtomicU64 = AtomicU64::new(0);

fn paths() -> &'static Mutex<BTreeMap<PathBuf, usize>> {
    static PATHS: OnceLock<Mutex<BTreeMap<PathBuf, usize>>> = OnceLock::new();
    PATHS.get_or_init(Mutex::default)
}

/// A registration removed when its final owner is dropped.
#[derive(Debug)]
pub struct VaultRegistration {
    path: PathBuf,
}

impl Drop for VaultRegistration {
    fn drop(&mut self) {
        let mut paths = paths().lock().unwrap_or_else(|error| error.into_inner());
        if let Some(count) = paths.get_mut(&self.path) {
            *count -= 1;
            if *count == 0 {
                paths.remove(&self.path);
            }
            GENERATION.fetch_add(1, Ordering::Release);
        }
    }
}

/// Makes a private vault discoverable by the shared unlock coordinator.
#[must_use]
pub fn register_vault(path: impl Into<PathBuf>) -> VaultRegistration {
    let path = path.into();
    *paths()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(path.clone())
        .or_default() += 1;
    GENERATION.fetch_add(1, Ordering::Release);
    VaultRegistration { path }
}

/// The registry generation, changed by every registration and unregistration.
///
/// Reading it does not take the registry lock.
pub fn registry_generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// All registered vault paths other than `owner`, in stable path order.
pub fn registered_vaults(owner: Option<&Path>) -> Vec<PathBuf> {
    paths()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .keys()
        .filter(|path| owner.is_none_or(|owner| path.as_path() != owner))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_is_generic_scoped_and_reference_counted() {
        let root = tempfile::tempdir().unwrap();
        let before = registry_generation();
        let first = root.path().join("first.seal");
        let second = root.path().join("second.seal");
        let first_registration = register_vault(&first);
        let second_registration = register_vault(&second);
        let duplicate = register_vault(&second);
        assert_eq!(registry_generation(), before.wrapping_add(3));
        assert!(registered_vaults(Some(&first)).contains(&second));
        drop(second_registration);
        assert_eq!(registry_generation(), before.wrapping_add(4));
        assert!(registered_vaults(Some(&first)).contains(&second));
        drop(duplicate);
        assert!(!registered_vaults(Some(&first)).contains(&second));
        drop(first_registration);
    }
}
