use super::parse::{parse_document_for_inventory, BlockKind, ParseStop, RawDocument};
use super::{ConfigError, Eligibility, EntryId, WriteBlock};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_EXPANDED_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub struct InventoryLimits {
    pub max_source_bytes: u64,
    pub max_total_bytes: u64,
    pub max_files: usize,
    pub max_include_depth: usize,
    pub max_include_patterns: usize,
    pub max_directory_entries: usize,
    pub max_glob_paths: usize,
    pub max_entries: usize,
    pub deadline: Duration,
}

impl Default for InventoryLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 1 << 20,
            max_total_bytes: 4 << 20,
            max_files: 64,
            max_include_depth: 16,
            max_include_patterns: 256,
            max_directory_entries: 4096,
            max_glob_paths: 256,
            max_entries: 1024,
            deadline: Duration::from_millis(500),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticKind {
    Missing,
    Unreadable,
    Oversized,
    InvalidUtf8,
    Cycle,
    DepthLimit,
    FileLimit,
    ByteLimit,
    PatternLimit,
    DirectoryLimit,
    GlobLimit,
    EntryLimit,
    Deadline,
    DynamicInclude,
    UnsupportedSyntax,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub path: PathBuf,
    pub line: Option<usize>,
    pub kind: DiagnosticKind,
    pub detail: String,
}

fn path_len(path: &Path) -> usize {
    path.as_os_str().to_string_lossy().len()
}

impl std::fmt::Debug for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Diagnostic")
            .field("path_len", &path_len(&self.path))
            .field("line", &self.line)
            .field("kind", &self.kind)
            .field("detail_len", &self.detail.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct IncludeFrame {
    pub parent: PathBuf,
    pub line: usize,
    pub scope: String,
}

impl std::fmt::Debug for IncludeFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncludeFrame")
            .field("parent_len", &path_len(&self.parent))
            .field("line", &self.line)
            .field("scope_len", &self.scope.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Provenance {
    pub file: PathBuf,
    pub line: usize,
    pub include_chain: Vec<IncludeFrame>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InventoryKind {
    Global,
    Host,
    Match,
}

impl std::fmt::Debug for Provenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provenance")
            .field("file_len", &path_len(&self.file))
            .field("line", &self.line)
            .field("include_chain", &self.include_chain)
            .finish()
    }
}

#[derive(Clone)]
pub struct InventoryEntry {
    pub id: EntryId,
    pub kind: InventoryKind,
    pub raw_header: Vec<u8>,
    pub aliases: Vec<String>,
    pub provenance: Provenance,
    pub eligibility: Eligibility,
    pub block_index: usize,
    pub directives: Vec<(String, Vec<u8>)>,
    /// Source line for each item in `directives`, in the same order.
    pub directive_lines: Vec<usize>,
}

impl std::fmt::Debug for InventoryEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InventoryEntry")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("raw_header_len", &self.raw_header.len())
            .field("alias_count", &self.aliases.len())
            .field(
                "alias_lengths",
                &self.aliases.iter().map(String::len).collect::<Vec<_>>(),
            )
            .field("provenance", &self.provenance)
            .field("eligibility", &self.eligibility)
            .field("block_index", &self.block_index)
            .field("directive_count", &self.directives.len())
            .field("directive_line_count", &self.directive_lines.len())
            .field(
                "directive_lengths",
                &self
                    .directives
                    .iter()
                    .map(|(keyword, value)| (keyword.len(), value.len()))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DependencyProbe {
    pub pattern: PathBuf,
    pub matches: Vec<PathBuf>,
}

impl std::fmt::Debug for DependencyProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DependencyProbe")
            .field("pattern_len", &path_len(&self.pattern))
            .field("match_count", &self.matches.len())
            .field(
                "match_path_lengths",
                &self
                    .matches
                    .iter()
                    .map(|path| path_len(path))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnixFileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub nlink: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DependencyState {
    pub path: PathBuf,
    pub existed: bool,
    pub bytes: Vec<u8>,
    #[cfg(unix)]
    pub identity: Option<UnixFileIdentity>,
}

impl std::fmt::Debug for DependencyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("DependencyState");
        debug
            .field("path_len", &path_len(&self.path))
            .field("existed", &self.existed)
            .field("bytes_len", &self.bytes.len());
        #[cfg(unix)]
        debug.field("identity", &self.identity);
        debug.finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub home: PathBuf,
    pub path: PathBuf,
    pub existed: bool,
    pub bytes: Vec<u8>,
    pub generation: u64,
    pub eligibility: Eligibility,
    #[cfg(unix)]
    pub mode: Option<u32>,
    #[cfg(unix)]
    pub(crate) identity: Option<UnixFileIdentity>,
    #[cfg(unix)]
    pub(crate) ssh_dir_identity: Option<UnixFileIdentity>,
    pub(crate) dependency_states: Vec<DependencyState>,
    pub(crate) dependency_probes: Vec<DependencyProbe>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("home_len", &path_len(&self.home))
            .field("path_len", &path_len(&self.path))
            .field("existed", &self.existed)
            .field("bytes_len", &self.bytes.len())
            .field("generation", &self.generation)
            .field("eligibility", &self.eligibility)
            .field("dependency_states", &self.dependency_states)
            .field("dependency_probes", &self.dependency_probes)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct Inventory {
    pub main: Snapshot,
    pub document: RawDocument,
    pub(crate) entries: Vec<InventoryEntry>,
    pub diagnostics: Vec<Diagnostic>,
    pub complete: bool,
    pub add_allowed: bool,
    pub canonical_or_final: bool,
    pub dependencies: Vec<PathBuf>,
}

thread_local! {
    static ENTRY_READ_COUNTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ENTRY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Inventory {
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The counted indexed immutable entry-read path available outside `robotou-core`.
    ///
    /// The public, hidden mutable APIs below are deliberately uncounted, so this counter is a
    /// renderer-work observation rather than an absolute boundary around all entry access.
    pub fn entry(&self, index: usize) -> Option<&InventoryEntry> {
        ENTRY_READ_COUNTING.with(|enabled| {
            if enabled.get() {
                ENTRY_READS.with(|count| count.set(count.get().saturating_add(1)));
            }
        });
        self.entries.get(index)
    }

    pub fn find_entry(
        &self,
        mut predicate: impl FnMut(&InventoryEntry) -> bool,
    ) -> Option<&InventoryEntry> {
        (0..self.entry_count())
            .filter_map(|index| self.entry(index))
            .find(|entry| predicate(entry))
    }

    pub fn any_entry(&self, predicate: impl FnMut(&InventoryEntry) -> bool) -> bool {
        self.find_entry(predicate).is_some()
    }

    /// Uncounted mutable access for fixtures and owned-model transformations.
    ///
    /// `doc(hidden)` does not make this API test-only.
    #[doc(hidden)]
    pub fn entry_mut(&mut self, index: usize) -> Option<&mut InventoryEntry> {
        self.entries.get_mut(index)
    }

    /// Uncounted mutable access; see [`Inventory::entry_mut`].
    #[doc(hidden)]
    pub fn for_each_entry_mut(&mut self, mut f: impl FnMut(&mut InventoryEntry)) {
        for entry in &mut self.entries {
            f(entry);
        }
    }

    /// Uncounted mutable access; see [`Inventory::entry_mut`].
    #[doc(hidden)]
    pub fn find_entry_mut(
        &mut self,
        mut predicate: impl FnMut(&InventoryEntry) -> bool,
    ) -> Option<&mut InventoryEntry> {
        self.entries.iter_mut().find(|entry| predicate(entry))
    }

    /// Uncounted mutable access; see [`Inventory::entry_mut`].
    #[doc(hidden)]
    pub fn retain_entries(&mut self, predicate: impl FnMut(&InventoryEntry) -> bool) {
        self.entries.retain(predicate);
    }

    /// Uncounted mutable access; see [`Inventory::entry_mut`].
    #[doc(hidden)]
    pub fn replace_entries(&mut self, entries: Vec<InventoryEntry>) {
        self.entries = entries;
    }

    /// Uncounted mutable access; see [`Inventory::entry_mut`].
    #[doc(hidden)]
    pub fn clear_entries(&mut self) {
        self.entries.clear();
    }

    /// Begin counting calls through [`Inventory::entry`], not the mutable APIs above.
    #[doc(hidden)]
    pub fn begin_entry_read_count() {
        ENTRY_READS.with(|count| count.set(0));
        ENTRY_READ_COUNTING.with(|enabled| enabled.set(true));
    }

    /// End immutable indexed-read counting; mutable access remains outside this total.
    #[doc(hidden)]
    pub fn end_entry_read_count() -> usize {
        ENTRY_READ_COUNTING.with(|enabled| enabled.set(false));
        ENTRY_READS.with(std::cell::Cell::get)
    }
}

impl std::fmt::Debug for Inventory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inventory")
            .field("main", &self.main)
            .field("document", &self.document)
            .field("entries", &self.entries)
            .field("diagnostic_count", &self.diagnostics.len())
            .field("complete", &self.complete)
            .field("add_allowed", &self.add_allowed)
            .field("canonical_or_final", &self.canonical_or_final)
            .field("dependency_count", &self.dependencies.len())
            .finish()
    }
}

pub fn load_inventory(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    limits: InventoryLimits,
) -> Result<Inventory, ConfigError> {
    let start = Instant::now();
    load_inventory_with_clock(home, env, limits, &|| start.elapsed())
}

pub fn load_inventory_with_clock(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    limits: InventoryLimits,
    clock: &dyn Fn() -> Duration,
) -> Result<Inventory, ConfigError> {
    load_inventory_inner(home, env, limits, clock, None)
}

#[cfg(test)]
pub(crate) struct TestHooks {
    pub child_open_count: std::cell::Cell<usize>,
    pub child_parsed_line_count: std::cell::Cell<usize>,
    pub directory_open_count: std::cell::Cell<usize>,
    pub fail_read_dir: Option<PathBuf>,
    /// Set when the walk reaches its final completion check, so a test clock can expire there.
    pub final_completion_stage: std::cell::Cell<bool>,
}

#[cfg(test)]
pub(crate) fn load_inventory_with_test_hooks(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    limits: InventoryLimits,
    clock: &dyn Fn() -> Duration,
    hooks: &TestHooks,
) -> Result<Inventory, ConfigError> {
    load_inventory_inner(home, env, limits, clock, Some(hooks))
}

fn load_inventory_inner(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    limits: InventoryLimits,
    clock: &dyn Fn() -> Duration,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] _hooks: Option<&()>,
) -> Result<Inventory, ConfigError> {
    let ssh_dir = home.join(".ssh");
    let main_path = ssh_dir.join("config");
    if limits.max_files == 0 || limits.max_total_bytes == 0 {
        return Err(ConfigError::LimitsExceeded);
    }
    let (bytes, existed, eligibility, _mode, _identity) = read_main(
        &main_path,
        limits.max_source_bytes.min(limits.max_total_bytes),
    )?;
    let generation = hash_bytes(&bytes, existed);
    let (document, parse_stop) =
        parse_document_for_inventory(&bytes, limits.max_entries, limits.deadline, clock);
    let mut walker = Walker {
        home,
        ssh_dir: ssh_dir.clone(),
        env,
        limits,
        clock,
        files: usize::from(existed),
        bytes: bytes.len() as u64,
        patterns: 0,
        directory_entries: 0,
        reading: Vec::new(),
        entries: Vec::new(),
        diagnostics: Vec::new(),
        dependencies: Vec::new(),
        dependency_states: Vec::new(),
        dependency_probes: Vec::new(),
        canonical_or_final: false,
        generation,
        #[cfg(test)]
        hooks,
    };
    if let Some(stop) = parse_stop {
        walker.parse_diagnostic(&main_path, stop);
    }
    if existed {
        let key = std::fs::canonicalize(&main_path).unwrap_or_else(|_| main_path.clone());
        walker.reading.push(key);
        walker.dependencies.push(main_path.clone());
        walker.process_document(&main_path, &bytes, &document, 0, Vec::new(), true);
        walker.reading.pop();
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in &walker.entries {
        if entry.kind == InventoryKind::Host {
            for alias in &entry.aliases {
                *counts.entry(alias.to_ascii_lowercase()).or_default() += 1;
            }
        }
    }
    for entry in &mut walker.entries {
        if entry.kind == InventoryKind::Host
            && entry
                .aliases
                .iter()
                .any(|a| counts.get(&a.to_ascii_lowercase()).copied().unwrap_or(0) > 1)
        {
            entry.eligibility = Eligibility::ReadOnly(WriteBlock::DuplicateAlias);
        } else if entry.provenance.file == main_path
            && entry.eligibility == Eligibility::Editable
            && eligibility != Eligibility::Editable
        {
            entry.eligibility = eligibility;
        }
    }
    walker.final_completion_check(&main_path);
    let complete = walker
        .diagnostics
        .iter()
        .all(|d| d.kind == DiagnosticKind::Missing);
    let main = Snapshot {
        home: home.to_path_buf(),
        path: main_path.clone(),
        existed,
        bytes: bytes.clone(),
        generation,
        eligibility,
        #[cfg(unix)]
        mode: _mode,
        #[cfg(unix)]
        identity: _identity,
        #[cfg(unix)]
        ssh_dir_identity: unix_path_identity(&ssh_dir),
        dependency_states: walker.dependency_states.clone(),
        dependency_probes: walker.dependency_probes.clone(),
    };
    let add_allowed =
        complete && !walker.canonical_or_final && main.eligibility == Eligibility::Editable;
    Ok(Inventory {
        main,
        document,
        entries: walker.entries,
        diagnostics: walker.diagnostics,
        complete,
        add_allowed,
        canonical_or_final: walker.canonical_or_final,
        dependencies: walker.dependencies,
    })
}

#[cfg(unix)]
type MainRead = (
    Vec<u8>,
    bool,
    Eligibility,
    Option<u32>,
    Option<UnixFileIdentity>,
);

#[cfg(not(unix))]
type MainRead = (Vec<u8>, bool, Eligibility, Option<u32>, Option<()>);

#[cfg(unix)]
fn read_main(path: &Path, limit: u64) -> Result<MainRead, ConfigError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), false, Eligibility::Editable, None, None));
        }
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok((
            Vec::new(),
            true,
            Eligibility::ReadOnly(WriteBlock::NonRegular),
            Some(meta.permissions().mode()),
            None,
        ));
    }
    if meta.len() > limit {
        return Err(ConfigError::LimitsExceeded);
    }
    let mode = meta.permissions().mode() & 0o7777;
    let eligibility = if meta.uid() != unsafe { libc::geteuid() } {
        Eligibility::ReadOnly(WriteBlock::WrongOwner)
    } else if mode & 0o7000 != 0 {
        Eligibility::ReadOnly(WriteBlock::SpecialMode)
    } else if mode & 0o022 != 0 {
        Eligibility::ReadOnly(WriteBlock::UnsafeMode)
    } else {
        Eligibility::Editable
    };
    let bytes = read_limited(path, limit)?;
    let identity = UnixFileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        uid: meta.uid(),
        gid: meta.gid(),
        mode,
        nlink: meta.nlink(),
    };
    Ok((bytes, true, eligibility, Some(mode), Some(identity)))
}

#[cfg(not(unix))]
fn read_main(path: &Path, limit: u64) -> Result<MainRead, ConfigError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), false, Eligibility::Editable, None, None));
        }
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok((
            Vec::new(),
            true,
            Eligibility::ReadOnly(WriteBlock::NonRegular),
            None,
            None,
        ));
    }
    if meta.len() > limit {
        return Err(ConfigError::LimitsExceeded);
    }
    Ok((
        read_limited(path, limit)?,
        true,
        Eligibility::Editable,
        None,
        None,
    ))
}

#[cfg(unix)]
pub(crate) fn unix_path_identity(path: &Path) -> Option<UnixFileIdentity> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| UnixFileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.permissions().mode() & 0o7777,
            nlink: meta.nlink(),
        })
}

#[cfg(unix)]
fn dependency_state(path: &Path, bytes: Option<&[u8]>) -> DependencyState {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let identity = std::fs::metadata(path).ok().map(|meta| UnixFileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.permissions().mode() & 0o7777,
        nlink: meta.nlink(),
    });
    DependencyState {
        path: path.to_path_buf(),
        existed: identity.is_some(),
        bytes: bytes.unwrap_or_default().to_vec(),
        identity,
    }
}

#[cfg(not(unix))]
fn dependency_state(path: &Path, bytes: Option<&[u8]>) -> DependencyState {
    DependencyState {
        path: path.to_path_buf(),
        existed: path.exists(),
        bytes: bytes.unwrap_or_default().to_vec(),
    }
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, ConfigError> {
    let file = File::open(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > limit {
        return Err(ConfigError::LimitsExceeded);
    }
    Ok(bytes)
}

struct Walker<'a> {
    home: &'a Path,
    ssh_dir: PathBuf,
    env: &'a dyn Fn(&str) -> Option<String>,
    limits: InventoryLimits,
    clock: &'a dyn Fn() -> Duration,
    files: usize,
    bytes: u64,
    patterns: usize,
    directory_entries: usize,
    reading: Vec<PathBuf>,
    entries: Vec<InventoryEntry>,
    diagnostics: Vec<Diagnostic>,
    dependencies: Vec<PathBuf>,
    dependency_states: Vec<DependencyState>,
    dependency_probes: Vec<DependencyProbe>,
    canonical_or_final: bool,
    generation: u64,
    #[cfg(test)]
    hooks: Option<&'a TestHooks>,
}

impl Walker<'_> {
    fn final_completion_check(&mut self, path: &Path) {
        #[cfg(test)]
        if let Some(hooks) = self.hooks {
            hooks.final_completion_stage.set(true);
        }
        self.expired(path);
    }

    fn expired(&mut self, path: &Path) -> bool {
        if (self.clock)() >= self.limits.deadline {
            self.diagnostic(
                path,
                None,
                DiagnosticKind::Deadline,
                "inventory deadline reached",
            );
            true
        } else {
            false
        }
    }

    fn diagnostic(
        &mut self,
        path: &Path,
        line: Option<usize>,
        kind: DiagnosticKind,
        detail: impl Into<String>,
    ) {
        if !self
            .diagnostics
            .iter()
            .any(|d| d.path == path && d.line == line && d.kind == kind)
        {
            self.diagnostics.push(Diagnostic {
                path: path.to_path_buf(),
                line,
                kind,
                detail: detail.into(),
            });
        }
    }

    fn parse_diagnostic(&mut self, path: &Path, stop: ParseStop) {
        let (kind, detail) = match stop {
            ParseStop::Deadline => (DiagnosticKind::Deadline, "inventory deadline reached"),
            ParseStop::EntryLimit => (DiagnosticKind::EntryLimit, "entry limit exceeded"),
            ParseStop::DirectiveLimit | ParseStop::LineLimit => (
                DiagnosticKind::UnsupportedSyntax,
                "editable parse limits exceeded",
            ),
        };
        self.diagnostic(path, None, kind, detail);
    }

    fn process_document(
        &mut self,
        path: &Path,
        bytes: &[u8],
        doc: &RawDocument,
        depth: usize,
        chain: Vec<IncludeFrame>,
        main: bool,
    ) {
        if self.expired(path) {
            return;
        }
        let invalid_utf8 =
            std::str::from_utf8(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes)).is_err();
        if invalid_utf8 {
            self.diagnostic(
                path,
                None,
                DiagnosticKind::InvalidUtf8,
                "source is not UTF-8",
            );
        } else if !doc.reliable {
            self.diagnostic(
                path,
                None,
                DiagnosticKind::UnsupportedSyntax,
                "unsupported or ambiguous syntax",
            );
        }
        for (bi, block) in doc.blocks.iter().enumerate() {
            if self.expired(path) {
                break;
            }
            if self.entries.len() >= self.limits.max_entries {
                self.diagnostic(
                    path,
                    Some(block.first_line),
                    DiagnosticKind::EntryLimit,
                    "entry limit exceeded",
                );
                break;
            }
            let header = block.header.map(|i| &doc.directives[i]);
            let aliases = header
                .and_then(|d| d.decoded_arguments.clone())
                .unwrap_or_default();
            let kind = match block.kind {
                BlockKind::Global => InventoryKind::Global,
                BlockKind::Host => InventoryKind::Host,
                BlockKind::Match => InventoryKind::Match,
            };
            let body_include = block
                .directives
                .iter()
                .skip(usize::from(header.is_some()))
                .any(|&i| {
                    doc.keyword(&doc.directives[i])
                        .eq_ignore_ascii_case(b"include")
                });
            let eligibility = eligibility_for(main, doc, block.kind, &aliases, body_include);
            let raw_header = header.map_or_else(Vec::new, |d| {
                bytes[d.full.start..doc.lines[d.line].content.end].to_vec()
            });
            let directives = block
                .directives
                .iter()
                .map(|&i| {
                    let d = &doc.directives[i];
                    (
                        String::from_utf8_lossy(doc.keyword(d)).into_owned(),
                        doc.argument_bytes(d).to_vec(),
                    )
                })
                .collect();
            let directive_lines = block
                .directives
                .iter()
                .map(|&i| doc.lines[doc.directives[i].line].line_number)
                .collect();
            self.entries.push(InventoryEntry {
                id: EntryId {
                    generation: self.generation,
                    occurrence: self.entries.len() as u32,
                    header_offset: header.map_or(block.start, |d| d.full.start) as u64,
                },
                kind,
                raw_header: raw_header.clone(),
                aliases: aliases.clone(),
                provenance: Provenance {
                    file: path.to_path_buf(),
                    line: block.first_line,
                    include_chain: chain.clone(),
                },
                eligibility,
                block_index: bi,
                directives,
                directive_lines,
            });
            let scope = if block.kind == BlockKind::Global {
                "global".to_string()
            } else {
                String::from_utf8_lossy(&raw_header).trim().to_string()
            };
            for &di in &block.directives {
                let d = &doc.directives[di];
                let key = doc.keyword(d);
                if key.eq_ignore_ascii_case(b"canonicalizehostname")
                    && d.decoded_arguments
                        .as_ref()
                        .and_then(|v| v.first())
                        .is_some_and(|v| !v.eq_ignore_ascii_case("no"))
                {
                    self.canonical_or_final = true;
                }
                if key.eq_ignore_ascii_case(b"match")
                    && d.decoded_arguments.as_ref().is_some_and(|a| {
                        a.iter().any(|v| {
                            v.eq_ignore_ascii_case("canonical") || v.eq_ignore_ascii_case("final")
                        })
                    })
                {
                    self.canonical_or_final = true;
                }
                if key.eq_ignore_ascii_case(b"include") {
                    let line = doc.lines[d.line].line_number;
                    let Some(patterns) = &d.decoded_arguments else {
                        self.diagnostic(
                            path,
                            Some(line),
                            DiagnosticKind::UnsupportedSyntax,
                            "invalid Include quoting",
                        );
                        continue;
                    };
                    for pattern in patterns {
                        let mut next = chain.clone();
                        next.push(IncludeFrame {
                            parent: path.to_path_buf(),
                            line,
                            scope: scope.clone(),
                        });
                        self.follow_pattern(path, line, pattern, depth, next);
                    }
                }
            }
        }
    }

    fn follow_pattern(
        &mut self,
        source: &Path,
        line: usize,
        pattern: &str,
        depth: usize,
        chain: Vec<IncludeFrame>,
    ) {
        if self.patterns >= self.limits.max_include_patterns {
            self.diagnostic(
                source,
                Some(line),
                DiagnosticKind::PatternLimit,
                "Include pattern limit exceeded",
            );
            return;
        }
        self.patterns += 1;
        let Some(expanded) = self.expand(pattern, source, line) else {
            if !self.expired(source) {
                self.diagnostic(source, Some(line), DiagnosticKind::DynamicInclude, pattern);
            }
            return;
        };
        if self.expired(source) {
            return;
        }
        let (paths, enumeration_failed) = self.glob_paths(&expanded, source, line);
        self.dependency_probes.push(DependencyProbe {
            pattern: if expanded.is_absolute() {
                expanded.clone()
            } else {
                self.ssh_dir.join(&expanded)
            },
            matches: paths.clone(),
        });
        if paths.is_empty() && !enumeration_failed && !self.expired(source) {
            self.diagnostic(
                &expanded,
                None,
                DiagnosticKind::Missing,
                "Include matched no file",
            );
        }
        for path in paths {
            if !path.exists() {
                self.dependency_states.push(dependency_state(&path, None));
                self.admit_read(&path, depth + 1);
                continue;
            }
            if !self.admit_read(&path, depth + 1) {
                continue;
            }
            let remaining = self.limits.max_total_bytes.saturating_sub(self.bytes);
            let cap = self.limits.max_source_bytes.min(remaining);
            let mut data = Vec::new();
            #[cfg(test)]
            if let Some(hooks) = self.hooks {
                hooks
                    .child_open_count
                    .set(hooks.child_open_count.get().saturating_add(1));
            }
            let result = File::open(&path)
                .and_then(|f| f.take(cap.saturating_add(1)).read_to_end(&mut data));
            self.bytes = self.bytes.saturating_add(data.len() as u64);
            match result {
                Ok(_) if data.len() as u64 > self.limits.max_source_bytes => {
                    self.diagnostic(&path, None, DiagnosticKind::Oversized, "source too large");
                }
                Ok(_) if data.len() as u64 > remaining => {
                    self.diagnostic(
                        &path,
                        None,
                        DiagnosticKind::ByteLimit,
                        "total byte limit exceeded",
                    );
                }
                Ok(_) => {
                    self.dependency_states
                        .push(dependency_state(&path, Some(&data)));
                    let (doc, stop) = parse_document_for_inventory(
                        &data,
                        self.limits.max_entries.saturating_sub(self.entries.len()),
                        self.limits.deadline,
                        self.clock,
                    );
                    #[cfg(test)]
                    if let Some(hooks) = self.hooks {
                        hooks.child_parsed_line_count.set(doc.lines.len());
                    }
                    if let Some(stop) = stop {
                        self.parse_diagnostic(&path, stop);
                    }
                    let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    self.dependencies.push(path.clone());
                    self.reading.push(key);
                    self.process_document(&path, &data, &doc, depth + 1, chain.clone(), false);
                    self.reading.pop();
                    if self.expired(&path) {
                        return;
                    }
                }
                Err(e) => self.diagnostic(&path, None, DiagnosticKind::Unreadable, e.to_string()),
            }
        }
    }

    fn admit_read(&mut self, path: &Path, depth: usize) -> bool {
        if self.expired(path) {
            return false;
        }
        if depth > self.limits.max_include_depth {
            self.diagnostic(
                path,
                None,
                DiagnosticKind::DepthLimit,
                "Include depth exceeded",
            );
            return false;
        }
        if self.files >= self.limits.max_files {
            self.diagnostic(path, None, DiagnosticKind::FileLimit, "file limit exceeded");
            return false;
        }
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if self.reading.contains(&key) {
            self.diagnostic(path, None, DiagnosticKind::Cycle, "Include cycle");
            return false;
        }
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) => {
                self.diagnostic(
                    path,
                    None,
                    if e.kind() == std::io::ErrorKind::NotFound {
                        DiagnosticKind::Missing
                    } else {
                        DiagnosticKind::Unreadable
                    },
                    e.to_string(),
                );
                return false;
            }
        };
        if !meta.is_file() {
            self.diagnostic(path, None, DiagnosticKind::Unreadable, "not a regular file");
            return false;
        }
        if meta.len() > self.limits.max_source_bytes {
            self.diagnostic(path, None, DiagnosticKind::Oversized, "source too large");
            return false;
        }
        let remaining = self.limits.max_total_bytes.saturating_sub(self.bytes);
        if meta.len() > remaining {
            self.diagnostic(
                path,
                None,
                DiagnosticKind::ByteLimit,
                "total byte limit exceeded",
            );
            return false;
        }
        self.files = self.files.saturating_add(1);
        true
    }

    fn expand(&mut self, pattern: &str, source: &Path, _line: usize) -> Option<PathBuf> {
        let home = self.home;
        let env = self.env;
        expand_os_pattern(home, env, pattern, &mut || self.expired(source))
    }

    fn glob_paths(&mut self, path: &Path, source: &Path, line: usize) -> (Vec<PathBuf>, bool) {
        if !path.components().any(component_has_wildcard) {
            return (
                vec![if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    self.ssh_dir.join(path)
                }],
                false,
            );
        }
        let mut paths = vec![if path.is_absolute() {
            PathBuf::new()
        } else {
            self.ssh_dir.clone()
        }];
        let mut failed = false;
        for component in path.components() {
            if self.expired(source) {
                return (paths, true);
            }
            let part = component.as_os_str();
            if !component_has_wildcard(component) {
                for base in &mut paths {
                    push_structural_component(base, component);
                }
                continue;
            }
            let Some(pattern_part) = part.to_str() else {
                self.diagnostic(
                    source,
                    Some(line),
                    DiagnosticKind::DynamicInclude,
                    "wildcard component is not representable as UTF-8",
                );
                return (Vec::new(), true);
            };
            let mut next = Vec::new();
            for base in &paths {
                if self.expired(source) {
                    return (next, true);
                }
                #[cfg(test)]
                if let Some(hooks) = self.hooks {
                    hooks
                        .directory_open_count
                        .set(hooks.directory_open_count.get().saturating_add(1));
                }
                let read = match std::fs::read_dir(base) {
                    Ok(read) => read,
                    Err(e) => {
                        failed = true;
                        self.diagnostic(base, None, DiagnosticKind::Unreadable, e.to_string());
                        continue;
                    }
                };
                for entry in read {
                    if self.expired(source) {
                        return (next, true);
                    }
                    #[cfg(test)]
                    let entry = if self
                        .hooks
                        .and_then(|hooks| hooks.fail_read_dir.as_ref())
                        .is_some_and(|failed_path| failed_path == base)
                    {
                        Err(std::io::Error::other("injected directory iterator failure"))
                    } else {
                        entry
                    };
                    if self.directory_entries >= self.limits.max_directory_entries {
                        self.diagnostic(
                            source,
                            Some(line),
                            DiagnosticKind::DirectoryLimit,
                            "directory entry limit exceeded",
                        );
                        return (next, true);
                    }
                    self.directory_entries = self.directory_entries.saturating_add(1);
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(e) => {
                            failed = true;
                            self.diagnostic(base, None, DiagnosticKind::Unreadable, e.to_string());
                            continue;
                        }
                    };
                    let name_os = entry.file_name();
                    let Some(name) = name_os.to_str() else {
                        failed = true;
                        self.diagnostic(
                            &entry.path(),
                            None,
                            DiagnosticKind::Unreadable,
                            "glob matched an unrepresentable file name",
                        );
                        continue;
                    };
                    if crate::ssh_hosts::glob_match(pattern_part, name, !cfg!(windows)) {
                        next.push(entry.path());
                    }
                    if next.len() >= self.limits.max_glob_paths {
                        self.diagnostic(
                            source,
                            Some(line),
                            DiagnosticKind::GlobLimit,
                            "glob path limit exceeded",
                        );
                        return (next, true);
                    }
                }
            }
            next.sort();
            paths = next;
        }
        (paths, failed)
    }
}

fn expand_os_pattern(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    pattern: &str,
    expired: &mut dyn FnMut() -> bool,
) -> Option<PathBuf> {
    if pattern.starts_with('~')
        && !pattern
            .as_bytes()
            .get(1)
            .is_none_or(|b| matches!(b, b'/' | b'\\'))
    {
        return None;
    }
    let bytes = pattern.as_bytes();
    let mut out = OsString::new();
    let mut at = 0;
    if pattern.starts_with('~') {
        out.push(home.as_os_str());
        at = 1;
    }
    let mut literal_start = at;
    while at < bytes.len() {
        if expired() {
            return None;
        }
        match bytes[at] {
            b'%' => {
                push_utf8_slice(&mut out, pattern, literal_start, at)?;
                match *bytes.get(at + 1)? {
                    b'%' => out.push("%"),
                    b'd' => out.push(home.as_os_str()),
                    _ => return None,
                }
                at += 2;
                literal_start = at;
            }
            b'$' if bytes.get(at + 1) == Some(&b'{') => {
                push_utf8_slice(&mut out, pattern, literal_start, at)?;
                let close = bytes[at + 2..].iter().position(|b| *b == b'}')? + at + 2;
                let name = std::str::from_utf8(&bytes[at + 2..close]).ok()?;
                out.push(env(name)?);
                at = close + 1;
                literal_start = at;
            }
            _ => {
                let ch = pattern[at..].chars().next()?;
                at += ch.len_utf8();
            }
        }
        if os_len(&out) > MAX_EXPANDED_PATH_BYTES {
            return None;
        }
    }
    push_utf8_slice(&mut out, pattern, literal_start, at)?;
    if os_len(&out) > MAX_EXPANDED_PATH_BYTES || expired() {
        return None;
    }
    Some(PathBuf::from(out))
}

fn push_utf8_slice(out: &mut OsString, text: &str, start: usize, end: usize) -> Option<()> {
    out.push(text.get(start..end)?);
    Some(())
}

#[cfg(unix)]
fn os_len(value: &OsStr) -> usize {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().len()
}

#[cfg(windows)]
fn os_len(value: &OsStr) -> usize {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().count().saturating_mul(2)
}

#[cfg(not(any(unix, windows)))]
fn os_len(value: &OsStr) -> usize {
    value.len()
}

fn path_part_has_wildcard(normal: bool, part: &OsStr) -> bool {
    normal
        && part
            .as_encoded_bytes()
            .iter()
            .any(|byte| matches!(byte, b'*' | b'?' | b'['))
}

#[cfg(target_os = "linux")]
pub(crate) fn probe_matches(pattern: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !pattern.components().any(component_has_wildcard) {
        return Ok(vec![pattern.to_path_buf()]);
    }
    let mut paths = vec![PathBuf::new()];
    for component in pattern.components() {
        if !component_has_wildcard(component) {
            for base in &mut paths {
                push_structural_component(base, component);
            }
            continue;
        }
        let part = component.as_os_str().to_str().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 Include glob")
        })?;
        let mut next = Vec::new();
        for base in &paths {
            for entry in std::fs::read_dir(base)? {
                let entry = entry?;
                let name = entry.file_name();
                if name
                    .to_str()
                    .is_some_and(|name| crate::ssh_hosts::glob_match(part, name, !cfg!(windows)))
                {
                    next.push(entry.path());
                }
            }
        }
        next.sort();
        paths = next;
    }
    Ok(paths)
}

fn component_has_wildcard(component: Component<'_>) -> bool {
    match component {
        Component::Normal(part) => path_part_has_wildcard(true, part),
        Component::Prefix(prefix) => path_part_has_wildcard(false, prefix.as_os_str()),
        Component::RootDir | Component::CurDir | Component::ParentDir => false,
    }
}

#[cfg(test)]
pub(crate) fn path_part_has_wildcard_for_test(normal: bool, part: &OsStr) -> bool {
    path_part_has_wildcard(normal, part)
}

fn push_structural_component(base: &mut PathBuf, component: Component<'_>) {
    match component {
        Component::Prefix(prefix) => base.push(prefix.as_os_str()),
        Component::RootDir => base.push(component.as_os_str()),
        Component::CurDir => base.push("."),
        Component::ParentDir => base.push(".."),
        Component::Normal(part) => base.push(part),
    }
}

#[cfg(test)]
pub(crate) fn expand_include_for_test(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    pattern: &str,
) -> Result<PathBuf, DiagnosticKind> {
    expand_os_pattern(home, env, pattern, &mut || false).ok_or(DiagnosticKind::DynamicInclude)
}

#[cfg(all(test, windows))]
pub(crate) fn path_before_first_wildcard(pattern: &Path, ssh_dir: &Path) -> PathBuf {
    let mut base = if pattern.is_absolute() {
        PathBuf::new()
    } else {
        ssh_dir.to_path_buf()
    };
    for component in pattern.components() {
        if component_has_wildcard(component) {
            break;
        }
        push_structural_component(&mut base, component);
    }
    base
}

fn eligibility_for(
    main: bool,
    doc: &RawDocument,
    kind: BlockKind,
    aliases: &[String],
    body_include: bool,
) -> Eligibility {
    if !main {
        return Eligibility::ReadOnly(WriteBlock::IncludedFile);
    }
    if !doc.reliable {
        return Eligibility::ReadOnly(WriteBlock::UnsupportedSyntax);
    }
    if kind == BlockKind::Match {
        return Eligibility::ReadOnly(WriteBlock::MatchBlock);
    }
    if kind == BlockKind::Global {
        return Eligibility::ReadOnly(WriteBlock::GlobalOptions);
    }
    if body_include {
        return Eligibility::ReadOnly(WriteBlock::ContainsInclude);
    }
    if aliases.len() != 1 || super::validate_alias(&aliases[0]).is_err() {
        return Eligibility::ReadOnly(WriteBlock::PatternsOrMultipleNames);
    }
    Eligibility::Editable
}

fn hash_bytes(bytes: &[u8], existed: bool) -> u64 {
    let mut h = 0xcbf29ce484222325u64 ^ u64::from(existed);
    for b in bytes {
        h = (h ^ u64::from(*b)).wrapping_mul(0x100000001b3);
    }
    h
}
