use super::{EntryDisposition, EntrySnapshot, EntryType, InventoryEntry, RootSpec, TransferError};
use robotou_core::scoped_fs::{is_git_metadata, EndpointPlatform, ScopedPath};

pub(crate) trait InventorySource {
    fn platform(&self) -> EndpointPlatform;
    fn stat(&self, path: &ScopedPath) -> Result<EntrySnapshot, TransferError>;
    /// Must include hidden and ignored entries. It must not follow links, and must preserve
    /// successful peers when another entry cannot be represented or inspected.
    fn list(
        &self,
        directory: &ScopedPath,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<InventoryListing, TransferError>;
}

#[derive(Debug, Default)]
pub(crate) struct InventoryListing {
    pub entries: Vec<(String, EntrySnapshot)>,
    pub issues: Vec<ListIssue>,
    pub complete: bool,
    pub cancelled: bool,
}

#[derive(Debug)]
pub(crate) struct ListIssue {
    pub name: Option<String>,
    pub message: String,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct InventoryLimits {
    pub entries: usize,
    pub depth: usize,
    pub path_bytes: usize,
    pub regular_file_bytes: u64,
}

impl Default for InventoryLimits {
    fn default() -> Self {
        Self {
            entries: 100_000,
            depth: 256,
            path_bytes: ScopedPath::DEFAULT_MAX_BYTES,
            regular_file_bytes: u64::MAX,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct InventoryReport {
    pub roots: Vec<RootSpec>,
    pub entries: Vec<InventoryEntry>,
    pub regular_files: u64,
    pub regular_file_bytes: u64,
    pub skipped_git: u64,
    pub skipped_links: u64,
    pub skipped_special: u64,
    pub errors: Vec<ScanError>,
    /// Directories or roots whose descendants are unknown.
    pub unknown_remainder: u64,
    pub cancelled: bool,
}

impl InventoryReport {
    pub fn complete(&self) -> bool {
        !self.cancelled && self.errors.is_empty() && self.unknown_remainder == 0
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ScanError {
    pub path: ScopedPath,
    pub message: String,
}

/// Builds a point-in-time, parent-first inventory. Callers must reject an incomplete report before
/// performing any write.
pub(crate) fn build_inventory(
    source: &dyn InventorySource,
    roots: Vec<RootSpec>,
    limits: InventoryLimits,
    cancelled: &dyn Fn() -> bool,
) -> Result<InventoryReport, TransferError> {
    let roots = deduplicate_roots(roots);
    let mut report = InventoryReport {
        roots,
        ..InventoryReport::default()
    };
    for root_index in 0..report.roots.len() {
        if cancelled() {
            report.cancelled = true;
            report.unknown_remainder += (report.roots.len() - root_index) as u64;
            break;
        }
        let root_path = report.roots[root_index].path.clone();
        if is_git_metadata(&report.roots[root_index].basename, source.platform()) {
            if report.entries.len() == limits.entries {
                report.errors.push(ScanError {
                    path: root_path,
                    message: format!("inventory exceeds {} entries", limits.entries),
                });
                report.unknown_remainder += 1;
                break;
            }
            report.skipped_git += 1;
            report.entries.push(InventoryEntry {
                root: root_index,
                source: root_path,
                relative: ScopedPath::root(),
                snapshot: EntrySnapshot {
                    kind: EntryType::Directory,
                    len: 0,
                    version: None,
                },
                disposition: EntryDisposition::GitExcluded,
            });
            continue;
        }
        match source.stat(&root_path) {
            Ok(snapshot) => {
                if let Err(error) = walk(
                    source,
                    &mut report,
                    root_index,
                    root_path.clone(),
                    ScopedPath::root(),
                    snapshot,
                    0,
                    limits,
                    cancelled,
                ) {
                    report.errors.push(ScanError {
                        path: root_path,
                        message: error.to_string(),
                    });
                    report.unknown_remainder += 1;
                }
            }
            Err(error) => {
                report.errors.push(ScanError {
                    path: root_path,
                    message: error.to_string(),
                });
                report.unknown_remainder += 1;
            }
        }
        if report.cancelled {
            report.unknown_remainder += (report.roots.len() - root_index - 1) as u64;
            break;
        }
    }
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    source: &dyn InventorySource,
    report: &mut InventoryReport,
    root: usize,
    path: ScopedPath,
    relative: ScopedPath,
    snapshot: EntrySnapshot,
    depth: usize,
    limits: InventoryLimits,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), TransferError> {
    if depth > limits.depth {
        return Err(TransferError::UnsafePath(format!(
            "inventory depth exceeds {} at {path}",
            limits.depth
        )));
    }
    if path.byte_len() > limits.path_bytes || relative.byte_len() > limits.path_bytes {
        return Err(TransferError::UnsafePath(format!(
            "inventory path exceeds {} bytes at {path}",
            limits.path_bytes
        )));
    }
    if report.entries.len() == limits.entries {
        return Err(TransferError::UnsafePath(format!(
            "inventory exceeds {} entries",
            limits.entries
        )));
    }

    let disposition = match snapshot.kind {
        EntryType::Link | EntryType::Junction => EntryDisposition::LinkSkipped,
        EntryType::Special => EntryDisposition::SpecialSkipped,
        EntryType::Directory | EntryType::RegularFile => EntryDisposition::Copy,
    };
    account(report, &snapshot, disposition, limits.regular_file_bytes)?;
    report.entries.push(InventoryEntry {
        root,
        source: path.clone(),
        relative: relative.clone(),
        snapshot: snapshot.clone(),
        disposition,
    });
    if snapshot.kind != EntryType::Directory || disposition != EntryDisposition::Copy {
        return Ok(());
    }
    if cancelled() {
        report.cancelled = true;
        report.unknown_remainder += 1;
        return Ok(());
    }

    let mut listing = match source.list(&path, cancelled) {
        Ok(listing) => listing,
        Err(error) => {
            report.errors.push(ScanError {
                path,
                message: error.to_string(),
            });
            report.unknown_remainder += 1;
            return Ok(());
        }
    };
    for issue in listing.issues {
        let issue_path = issue
            .name
            .as_deref()
            .and_then(|name| {
                path.join_name(name.as_ref(), source.platform(), limits.path_bytes)
                    .ok()
            })
            .unwrap_or_else(|| path.clone());
        report.errors.push(ScanError {
            path: issue_path,
            message: issue.message,
        });
    }
    if !listing.complete {
        report.unknown_remainder += 1;
    }
    if listing.cancelled || cancelled() {
        report.cancelled = true;
    }
    listing
        .entries
        .sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (name, child_snapshot) in listing.entries {
        if cancelled() {
            report.cancelled = true;
            report.unknown_remainder += 1;
            break;
        }
        let child_path = path
            .join_name(name.as_ref(), source.platform(), limits.path_bytes)
            .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
        let child_relative = relative
            .join_name(name.as_ref(), source.platform(), limits.path_bytes)
            .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
        if is_git_metadata(&name, source.platform()) {
            if report.entries.len() == limits.entries {
                return Err(TransferError::UnsafePath(format!(
                    "inventory exceeds {} entries",
                    limits.entries
                )));
            }
            report.skipped_git += 1;
            report.entries.push(InventoryEntry {
                root,
                source: child_path,
                relative: child_relative,
                snapshot: child_snapshot,
                disposition: EntryDisposition::GitExcluded,
            });
            continue;
        }
        walk(
            source,
            report,
            root,
            child_path,
            child_relative,
            child_snapshot,
            depth + 1,
            limits,
            cancelled,
        )?;
        if report.cancelled {
            break;
        }
    }
    Ok(())
}

fn account(
    report: &mut InventoryReport,
    snapshot: &EntrySnapshot,
    disposition: EntryDisposition,
    byte_limit: u64,
) -> Result<(), TransferError> {
    match disposition {
        EntryDisposition::Copy if snapshot.kind == EntryType::RegularFile => {
            report.regular_files = report.regular_files.checked_add(1).ok_or_else(|| {
                TransferError::UnsafePath("regular-file count overflow".to_owned())
            })?;
            report.regular_file_bytes = report
                .regular_file_bytes
                .checked_add(snapshot.len)
                .ok_or_else(|| TransferError::UnsafePath("size sum overflow".to_owned()))?;
            if report.regular_file_bytes > byte_limit {
                return Err(TransferError::UnsafePath(format!(
                    "inventory byte sum exceeds {byte_limit}"
                )));
            }
        }
        EntryDisposition::LinkSkipped => report.skipped_links += 1,
        EntryDisposition::SpecialSkipped => report.skipped_special += 1,
        _ => {}
    }
    Ok(())
}

fn deduplicate_roots(mut roots: Vec<RootSpec>) -> Vec<RootSpec> {
    roots.sort_by(|a, b| {
        a.path
            .components()
            .len()
            .cmp(&b.path.components().len())
            .then_with(|| a.path.to_string().cmp(&b.path.to_string()))
    });
    let mut result: Vec<RootSpec> = Vec::new();
    for root in roots {
        if result.iter().any(|kept| {
            let kept_components: Vec<_> = kept.path.components().collect();
            let root_components: Vec<_> = root.path.components().collect();
            kept_components == root_components
                || (kept_components.len() < root_components.len()
                    && root_components.starts_with(&kept_components))
        }) {
            continue;
        }
        result.push(root);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    type FakeListing = Result<Vec<(String, EntrySnapshot)>, &'static str>;

    struct Fake {
        entries: HashMap<String, EntrySnapshot>,
        lists: HashMap<String, FakeListing>,
    }

    impl InventorySource for Fake {
        fn platform(&self) -> EndpointPlatform {
            EndpointPlatform::Unix
        }
        fn stat(&self, path: &ScopedPath) -> Result<EntrySnapshot, TransferError> {
            self.entries
                .get(&path.to_string())
                .cloned()
                .ok_or_else(|| TransferError::Io("missing".to_owned()))
        }
        fn list(
            &self,
            directory: &ScopedPath,
            _cancelled: &dyn Fn() -> bool,
        ) -> Result<InventoryListing, TransferError> {
            self.lists
                .get(&directory.to_string())
                .cloned()
                .unwrap_or(Ok(Vec::new()))
                .map(|entries| InventoryListing {
                    entries,
                    complete: true,
                    ..InventoryListing::default()
                })
                .map_err(|error| TransferError::Io(error.to_owned()))
        }
    }

    fn snap(kind: EntryType, len: u64) -> EntrySnapshot {
        EntrySnapshot {
            kind,
            len,
            version: None,
        }
    }
    fn path(names: &[&str]) -> ScopedPath {
        ScopedPath::from_names(names, EndpointPlatform::Unix, 1024).unwrap()
    }
    fn root(names: &[&str]) -> RootSpec {
        RootSpec {
            path: path(names),
            basename: names.last().unwrap().to_string(),
        }
    }

    #[test]
    fn walks_folded_roots_parent_first_with_empty_hidden_and_ignored_entries() {
        let dir = snap(EntryType::Directory, 0);
        let file = snap(EntryType::RegularFile, 3);
        let fake = Fake {
            entries: HashMap::from([("tree".into(), dir.clone())]),
            lists: HashMap::from([
                (
                    "tree".into(),
                    Ok(vec![
                        ("ignored.tmp".into(), file.clone()),
                        ("empty".into(), dir.clone()),
                        (".hidden".into(), file.clone()),
                    ]),
                ),
                ("tree/empty".into(), Ok(vec![])),
            ]),
        };
        let report = build_inventory(
            &fake,
            vec![root(&["tree"]), root(&["tree", "empty"])],
            InventoryLimits::default(),
            &|| false,
        )
        .unwrap();
        assert!(report.complete());
        assert_eq!(report.roots.len(), 1, "parent root deduplicates child mark");
        let names: Vec<_> = report
            .entries
            .iter()
            .map(|e| e.source.to_string())
            .collect();
        assert_eq!(
            names,
            ["tree", "tree/.hidden", "tree/empty", "tree/ignored.tmp"]
        );
    }

    #[test]
    fn git_links_junctions_and_specials_are_reported_not_followed() {
        let dir = snap(EntryType::Directory, 0);
        let fake = Fake {
            entries: HashMap::from([("tree".into(), dir.clone())]),
            lists: HashMap::from([(
                "tree".into(),
                Ok(vec![
                    (".git".into(), dir),
                    ("link".into(), snap(EntryType::Link, 0)),
                    ("junction".into(), snap(EntryType::Junction, 0)),
                    ("fifo".into(), snap(EntryType::Special, 0)),
                ]),
            )]),
        };
        let report = build_inventory(
            &fake,
            vec![root(&["tree"])],
            InventoryLimits::default(),
            &|| false,
        )
        .unwrap();
        assert_eq!(
            (
                report.skipped_git,
                report.skipped_links,
                report.skipped_special
            ),
            (1, 2, 1)
        );
        assert_eq!(report.entries.len(), 5);
    }

    #[test]
    fn explicitly_selected_git_root_is_excluded_without_listing() {
        let fake = Fake {
            entries: HashMap::new(),
            lists: HashMap::from([(".git".into(), Err("must not list or stat"))]),
        };
        let report = build_inventory(
            &fake,
            vec![root(&[".git"])],
            InventoryLimits::default(),
            &|| false,
        )
        .unwrap();
        assert!(report.complete());
        assert_eq!(report.skipped_git, 1);
        assert_eq!(report.entries[0].disposition, EntryDisposition::GitExcluded);
    }

    #[test]
    fn all_inventory_limits_fail_instead_of_returning_a_truncated_success() {
        let dir = snap(EntryType::Directory, 0);
        let file = snap(EntryType::RegularFile, 8);
        let fake = Fake {
            entries: HashMap::from([("tree".into(), dir.clone())]),
            lists: HashMap::from([
                ("tree".into(), Ok(vec![("deep".into(), dir)])),
                ("tree/deep".into(), Ok(vec![("long-name".into(), file)])),
            ]),
        };
        for limits in [
            InventoryLimits {
                entries: 1,
                ..InventoryLimits::default()
            },
            InventoryLimits {
                depth: 1,
                ..InventoryLimits::default()
            },
            InventoryLimits {
                path_bytes: 8,
                ..InventoryLimits::default()
            },
            InventoryLimits {
                regular_file_bytes: 7,
                ..InventoryLimits::default()
            },
        ] {
            let report = build_inventory(&fake, vec![root(&["tree"])], limits, &|| false).unwrap();
            assert!(!report.complete());
            assert_eq!(report.errors.len(), 1);
            assert_eq!(report.unknown_remainder, 1);
        }
    }

    #[test]
    fn unreadable_and_cancelled_scans_state_unknown_remainder() {
        let dir = snap(EntryType::Directory, 0);
        let unreadable = Fake {
            entries: HashMap::from([("tree".into(), dir)]),
            lists: HashMap::from([("tree".into(), Err("permission denied"))]),
        };
        let report = build_inventory(
            &unreadable,
            vec![root(&["tree"])],
            InventoryLimits::default(),
            &|| false,
        )
        .unwrap();
        assert!(!report.complete());
        assert_eq!(report.unknown_remainder, 1);
        assert_eq!(report.errors.len(), 1);

        let cancelled = build_inventory(
            &unreadable,
            vec![root(&["tree"]), root(&["other"])],
            InventoryLimits::default(),
            &|| true,
        )
        .unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.unknown_remainder, 2);
    }
}
