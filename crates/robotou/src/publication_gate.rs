//! App-owned publication admission shared by editors and local publishers.

use robotou_core::{DirtyPathHook, LocalPublicationGate, LocalPublicationGuard};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The single app-owned gate used for every local file publication.
#[derive(Clone, Debug)]
pub(crate) struct PublicationGate {
    shared: Arc<LocalPublicationGate>,
}

impl Default for PublicationGate {
    fn default() -> Self {
        Self {
            shared: Arc::new(LocalPublicationGate::default()),
        }
    }
}

impl PublicationGate {
    /// Creates an editor hook that resolves a file's key when the buffer is attached or renamed.
    /// Clean-to-dirty notifications then use that cached key without filesystem work.
    pub(crate) fn editor_hook(&self) -> DirtyPathHook {
        let normalize = |path: &Path| normalize_local_path(path);
        let gate = Arc::clone(&self.shared);
        DirtyPathHook::new_checked_normalized(normalize, move |key, dirty| {
            if !dirty {
                return true;
            }
            gate.try_set_dirty_normalized(key.to_path_buf(), Duration::from_millis(25))
        })
    }

    pub(crate) fn synchronize_dirty<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) {
        let normalized: HashSet<PathBuf> = paths.into_iter().map(normalize_local_path).collect();
        self.shared
            .synchronize_dirty(normalized.iter().map(PathBuf::as_path));
    }

    pub(crate) fn is_dirty(&self, path: &Path) -> bool {
        let key = normalize_local_path(path);
        self.shared.is_dirty_normalized(&key)
    }

    pub(crate) fn admit(&self, path: &Path) -> Option<LocalPublicationGuard> {
        self.shared.admit_normalized(normalize_local_path(path))
    }

    /// Temporary compatibility handle for FileWeb. FileWeb should adopt `PublicationGate`
    /// directly so no subsystem can accidentally construct a separate gate.
    pub(crate) fn shared_for_file_web(&self) -> Arc<LocalPublicationGate> {
        Arc::clone(&self.shared)
    }

    #[cfg(test)]
    pub(crate) fn mark_dirty(&self, path: &Path) {
        self.shared
            .set_dirty_normalized(normalize_local_path(path), true);
    }
}

fn normalize_local_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut existing = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        if let Ok(mut resolved) = std::fs::canonicalize(existing) {
            for component in suffix.iter().rev() {
                resolved.push(component);
            }
            return lexical_normalize(resolved);
        }
        let Some(name) = existing.file_name() else {
            return lexical_normalize(absolute);
        };
        suffix.push(name.to_owned());
        let Some(parent) = existing.parent() else {
            return lexical_normalize(absolute);
        };
        existing = parent;
    }
}

fn lexical_normalize(path: PathBuf) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_hook_and_publisher_share_the_same_normalized_key() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("folder/file.txt");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let gate = PublicationGate::default();
        let hook = gate.editor_hook();
        let key = hook.normalize(&file);
        hook.notify(&key, true);
        assert!(gate.is_dirty(&file));
        assert!(gate.admit(&file).is_none());
    }
}
