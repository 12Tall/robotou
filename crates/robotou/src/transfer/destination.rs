use super::{EntryType, InventoryEntry, RootSpec, TransferError};
use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub(crate) enum DestinationMode {
    /// Folder and marked-root transfers place each root basename below this container.
    Container(ScopedPath),
    /// Legacy one-file commands name the exact target path.
    SingleFileTarget(ScopedPath),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PlannedDestination {
    pub entry: usize,
    pub path: ScopedPath,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DestinationCollision {
    pub first_entry: usize,
    pub second_entry: usize,
    pub path: ScopedPath,
}

#[derive(Debug)]
pub(crate) struct DestinationPlan {
    pub entries: Vec<PlannedDestination>,
    pub collisions: Vec<DestinationCollision>,
}

pub(crate) fn plan_destinations(
    roots: &[RootSpec],
    entries: &[InventoryEntry],
    mode: DestinationMode,
    platform: EndpointPlatform,
    max_path_bytes: usize,
) -> Result<DestinationPlan, TransferError> {
    if matches!(mode, DestinationMode::SingleFileTarget(_))
        && (roots.len() != 1
            || entries.len() != 1
            || entries[0].snapshot.kind != EntryType::RegularFile)
    {
        return Err(TransferError::UnsafePath(
            "an explicit target is only valid for one regular file".to_owned(),
        ));
    }
    let mut planned = Vec::with_capacity(entries.len());
    let mut by_key = HashMap::new();
    let mut collisions = Vec::new();
    for (entry_index, entry) in entries.iter().enumerate() {
        if entry.disposition != super::EntryDisposition::Copy {
            continue;
        }
        let path = match &mode {
            DestinationMode::SingleFileTarget(target) => target.clone(),
            DestinationMode::Container(container) => {
                let root = roots.get(entry.root).ok_or_else(|| {
                    TransferError::UnsafePath("inventory refers to a missing root".to_owned())
                })?;
                let mut destination = container
                    .join_name(root.basename.as_ref(), platform, max_path_bytes)
                    .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
                for component in entry.relative.components() {
                    destination = destination
                        .join_name(component.as_ref(), platform, max_path_bytes)
                        .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
                }
                destination
            }
        };
        // Planning rejects only exact duplicate names produced by the mapping. Filesystem name
        // aliases are discovered atomically by no-replace creation in the actual parent.
        if let Some(first_entry) = by_key.insert(path.clone(), entry_index) {
            collisions.push(DestinationCollision {
                first_entry,
                second_entry: entry_index,
                path: path.clone(),
            });
        }
        planned.push(PlannedDestination {
            entry: entry_index,
            path,
        });
    }
    Ok(DestinationPlan {
        entries: planned,
        collisions,
    })
}

/// Refuses overlap before any write. `source_endpoint == destination_endpoint` identifies the same
/// local root or the same workspace capability; unrelated endpoints may have identical path text.
pub(crate) fn validate_no_overlap(
    source_endpoint: &str,
    source_roots: &[RootSpec],
    destination_endpoint: &str,
    destination: &ScopedPath,
    platform: EndpointPlatform,
    protected: &[ScopedPath],
) -> Result<(), TransferError> {
    if protected.iter().any(|path| {
        path.collision_key(platform) == destination.collision_key(platform)
            || path.is_ancestor_of(destination, platform)
    }) {
        return Err(TransferError::UnsafePath(
            "destination overlaps robotou private data/cache".to_owned(),
        ));
    }
    if source_endpoint != destination_endpoint {
        return Ok(());
    }
    for root in source_roots {
        let mapped_root = destination
            .join_name(
                root.basename.as_ref(),
                platform,
                ScopedPath::DEFAULT_MAX_BYTES,
            )
            .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
        if root.path.collision_key(platform) == destination.collision_key(platform)
            || root.path.is_ancestor_of(destination, platform)
            || root.path.collision_key(platform) == mapped_root.collision_key(platform)
            || root.path.is_ancestor_of(&mapped_root, platform)
        {
            return Err(TransferError::UnsafePath(
                "source and destination overlap".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Directory-directory is a merge. Every other unequal kind is a non-destructive mismatch: it
/// may be skipped or cancelled, but never recursively removed by this engine.
pub(crate) fn compatible_target(source: EntryType, target: EntryType) -> bool {
    matches!(
        (source, target),
        (EntryType::Directory, EntryType::Directory)
            | (EntryType::RegularFile, EntryType::RegularFile)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::{EntryDisposition, EntrySnapshot};

    fn path(names: &[&str], platform: EndpointPlatform) -> ScopedPath {
        ScopedPath::from_names(names, platform, 1024).unwrap()
    }
    fn root(name: &str, at: &[&str], platform: EndpointPlatform) -> RootSpec {
        RootSpec {
            path: path(at, platform),
            basename: name.to_owned(),
        }
    }
    fn entry(
        root: usize,
        rel: &[&str],
        kind: EntryType,
        platform: EndpointPlatform,
    ) -> InventoryEntry {
        InventoryEntry {
            root,
            source: path(rel, platform),
            relative: path(rel, platform),
            snapshot: EntrySnapshot {
                kind,
                len: 0,
                version: None,
            },
            disposition: EntryDisposition::Copy,
        }
    }

    #[test]
    fn folders_and_marked_roots_keep_root_basename_and_relative_suffix() {
        let p = EndpointPlatform::Unix;
        let roots = [
            root("docs", &["picked", "docs"], p),
            root("src", &["src"], p),
        ];
        let entries = [
            entry(0, &[], EntryType::Directory, p),
            entry(0, &["nested", "a.md"], EntryType::RegularFile, p),
            entry(1, &["lib.rs"], EntryType::RegularFile, p),
        ];
        let plan = plan_destinations(
            &roots,
            &entries,
            DestinationMode::Container(path(&["out"], p)),
            p,
            1024,
        )
        .unwrap();
        let paths: Vec<_> = plan.entries.iter().map(|e| e.path.to_string()).collect();
        assert_eq!(
            paths,
            ["out/docs", "out/docs/nested/a.md", "out/src/lib.rs"]
        );
    }

    #[test]
    fn exact_duplicate_basenames_are_explicit_collisions() {
        let p = EndpointPlatform::Windows;
        let roots = [root("docs", &["one"], p), root("docs", &["two"], p)];
        let entries = [
            entry(0, &[], EntryType::Directory, p),
            entry(1, &[], EntryType::Directory, p),
        ];
        let plan = plan_destinations(
            &roots,
            &entries,
            DestinationMode::Container(ScopedPath::root()),
            p,
            1024,
        )
        .unwrap();
        assert_eq!(plan.collisions.len(), 1);
    }

    #[test]
    fn case_and_unicode_siblings_are_left_for_the_filesystem() {
        let p = EndpointPlatform::Unix;
        let roots = [
            root("Readme", &["one"], p),
            root("README", &["two"], p),
            root("日本語.txt", &["three"], p),
            root("中文.md", &["four"], p),
        ];
        let entries = [
            entry(0, &[], EntryType::RegularFile, p),
            entry(1, &[], EntryType::RegularFile, p),
            entry(2, &[], EntryType::RegularFile, p),
            entry(3, &[], EntryType::RegularFile, p),
        ];
        let plan = plan_destinations(
            &roots,
            &entries,
            DestinationMode::Container(ScopedPath::root()),
            p,
            1024,
        )
        .unwrap();
        assert!(plan.collisions.is_empty());
    }

    #[test]
    fn excluded_invalid_destination_name_does_not_abort_peers() {
        let source = EndpointPlatform::Unix;
        let roots = [root("tree", &["tree"], source)];
        let mut excluded = entry(0, &["bad:name"], EntryType::Link, source);
        excluded.disposition = EntryDisposition::LinkSkipped;
        let entries = [
            entry(0, &["good.txt"], EntryType::RegularFile, source),
            excluded,
        ];
        let plan = plan_destinations(
            &roots,
            &entries,
            DestinationMode::Container(ScopedPath::root()),
            EndpointPlatform::Windows,
            1024,
        )
        .unwrap();
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].entry, 0);
    }

    #[test]
    fn legacy_single_file_target_is_exact_and_rejects_folders() {
        let p = EndpointPlatform::Unix;
        let roots = [root("source.txt", &["source.txt"], p)];
        let file = [entry(0, &[], EntryType::RegularFile, p)];
        let target = path(&["renamed.txt"], p);
        let plan = plan_destinations(
            &roots,
            &file,
            DestinationMode::SingleFileTarget(target.clone()),
            p,
            1024,
        )
        .unwrap();
        assert_eq!(plan.entries[0].path, target);
        let folder = [entry(0, &[], EntryType::Directory, p)];
        assert!(plan_destinations(
            &roots,
            &folder,
            DestinationMode::SingleFileTarget(path(&["x"], p)),
            p,
            1024,
        )
        .is_err());
    }

    #[test]
    fn overlap_and_private_paths_are_refused() {
        let p = EndpointPlatform::Unix;
        let roots = [root("src", &["work", "src"], p)];
        assert!(validate_no_overlap(
            "local",
            &roots,
            "local",
            &path(&["work", "src", "copy"], p),
            p,
            &[],
        )
        .is_err());
        assert!(validate_no_overlap(
            "local",
            &roots,
            "workspace",
            &path(&["cache", "copies"], p),
            p,
            &[path(&["cache"], p)],
        )
        .is_err());
    }

    #[test]
    fn file_directory_mismatch_is_never_compatible() {
        assert!(!compatible_target(
            EntryType::RegularFile,
            EntryType::Directory
        ));
        assert!(!compatible_target(
            EntryType::Directory,
            EntryType::RegularFile
        ));
        assert!(compatible_target(
            EntryType::Directory,
            EntryType::Directory
        ));
    }
}
