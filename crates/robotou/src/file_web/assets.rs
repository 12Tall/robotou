//! Explicit, document-scoped grants for immutable preview assets.
//!
//! Browser requests name only random document and asset IDs. Filesystem paths are accepted only
//! while constructing a grant through an already-confined source; serving never performs I/O
//! against a workspace or host.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, RwLock};

use robotou_core::capability::random_text;
use robotou_core::scoped_fs::{EndpointPlatform, ScopedFsError, ScopedPath, ScopedRoot};

pub const DEFAULT_ASSET_COUNT: usize = 128;
pub const DEFAULT_ASSET_BYTES: usize = 512 * 1024 * 1024;
pub const DEFAULT_SINGLE_ASSET_BYTES: usize = 256 * 1024 * 1024;
pub const DEFAULT_DISCOVERY_DEPTH: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DocumentAssetId(String);

impl DocumentAssetId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_opaque(value: String) -> Self {
        Self(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AssetId(String);

impl AssetId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_opaque(value: String) -> Self {
        Self(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetKind {
    Html,
    Markdown,
    Css,
    Script,
    Image,
    Audio,
    Video,
    Font,
    Pdf,
    Text,
}

#[derive(Clone)]
pub struct Snapshot {
    backing: Arc<SnapshotBacking>,
    mime: &'static str,
    kind: AssetKind,
}

enum SnapshotBacking {
    Memory(Arc<[u8]>),
    Disk {
        file: tempfile::NamedTempFile,
        len: usize,
    },
}

impl Snapshot {
    pub fn new(bytes: Vec<u8>, mime: &'static str, kind: AssetKind) -> Self {
        Self {
            backing: Arc::new(SnapshotBacking::Memory(bytes.into())),
            mime,
            kind,
        }
    }

    fn from_fetched(
        bytes: Vec<u8>,
        mime: &'static str,
        kind: AssetKind,
    ) -> Result<Self, AssetError> {
        let len = bytes.len();
        let mut file = tempfile::NamedTempFile::new().map_err(|error| {
            AssetError::Source(format!("could not create asset snapshot: {error}"))
        })?;
        file.write_all(&bytes)
            .and_then(|()| file.as_file().sync_all())
            .map_err(|error| {
                AssetError::Source(format!("could not freeze asset snapshot: {error}"))
            })?;
        Ok(Self {
            backing: Arc::new(SnapshotBacking::Disk { file, len }),
            mime,
            kind,
        })
    }

    pub fn read_all(&self) -> Result<Vec<u8>, AssetError> {
        self.read_range(0, self.len())
    }

    /// Reads exactly the selected half-open range from the immutable snapshot.
    pub fn read_range(&self, start: usize, end: usize) -> Result<Vec<u8>, AssetError> {
        let mut bytes = Vec::with_capacity(end.saturating_sub(start));
        self.write_range(start, end, &mut bytes)?;
        Ok(bytes)
    }

    pub(crate) fn write_range(
        &self,
        start: usize,
        end: usize,
        output: &mut dyn Write,
    ) -> Result<(), AssetError> {
        if start > end || end > self.len() {
            return Err(AssetError::Source("snapshot range is out of bounds".into()));
        }
        match &*self.backing {
            SnapshotBacking::Memory(bytes) => output
                .write_all(&bytes[start..end])
                .map_err(|error| AssetError::Source(error.to_string())),
            SnapshotBacking::Disk { file, .. } => {
                let mut file = file.reopen().map_err(|error| {
                    AssetError::Source(format!("could not reopen asset snapshot: {error}"))
                })?;
                file.seek(SeekFrom::Start(start as u64)).map_err(|error| {
                    AssetError::Source(format!("could not seek asset snapshot: {error}"))
                })?;
                let mut remaining = end - start;
                let mut chunk = [0_u8; 64 * 1024];
                while remaining > 0 {
                    let count = remaining.min(chunk.len());
                    file.read_exact(&mut chunk[..count]).map_err(|error| {
                        AssetError::Source(format!("could not read asset snapshot: {error}"))
                    })?;
                    output
                        .write_all(&chunk[..count])
                        .map_err(|error| AssetError::Source(error.to_string()))?;
                    remaining -= count;
                }
                Ok(())
            }
        }
    }

    pub fn len(&self) -> usize {
        match &*self.backing {
            SnapshotBacking::Memory(bytes) => bytes.len(),
            SnapshotBacking::Disk { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn mime(&self) -> &'static str {
        self.mime
    }

    pub fn kind(&self) -> AssetKind {
        self.kind
    }
}

pub trait FrozenAssetSource: Send + Sync + 'static {
    /// Reads a regular file through a source-side confinement gate. Implementations must reject
    /// links/reparse points and must fail rather than truncate at `limit`.
    fn read_frozen(&self, path: &ScopedPath, limit: usize) -> Result<Vec<u8>, AssetError>;
}

/// Local implementation backed by the core no-follow, descriptor-pinned scoped filesystem.
pub struct LocalAssetSource {
    root: ScopedRoot,
}

impl LocalAssetSource {
    pub fn open(root: &Path) -> Result<Self, AssetError> {
        Ok(Self {
            root: ScopedRoot::open(root).map_err(AssetError::Scoped)?,
        })
    }
}

impl FrozenAssetSource for LocalAssetSource {
    fn read_frozen(&self, path: &ScopedPath, limit: usize) -> Result<Vec<u8>, AssetError> {
        self.root.read(path, limit).map_err(AssetError::Scoped)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AssetBudgets {
    pub maximum_assets: usize,
    pub maximum_total_bytes: usize,
    pub maximum_asset_bytes: usize,
}

impl Default for AssetBudgets {
    fn default() -> Self {
        Self {
            maximum_assets: DEFAULT_ASSET_COUNT,
            maximum_total_bytes: DEFAULT_ASSET_BYTES,
            maximum_asset_bytes: DEFAULT_SINGLE_ASSET_BYTES,
        }
    }
}

#[derive(Debug)]
pub enum AssetError {
    InvalidReference(String),
    OutsideScope(String),
    UnsupportedType(String),
    UnknownDocument,
    UnknownAsset,
    Revoked,
    CountBudget { maximum: usize },
    ByteBudget { maximum: usize },
    AssetTooLarge { maximum: usize },
    Scoped(ScopedFsError),
    Source(String),
}

impl fmt::Display for AssetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidReference(value) => write!(formatter, "invalid asset reference: {value}"),
            Self::OutsideScope(value) => {
                write!(formatter, "asset is outside the approved scope: {value}")
            }
            Self::UnsupportedType(value) => write!(formatter, "asset type is not allowed: {value}"),
            Self::UnknownDocument => formatter.write_str("unknown document asset grant"),
            Self::UnknownAsset => formatter.write_str("unknown asset ID"),
            Self::Revoked => formatter.write_str("document asset grant was revoked"),
            Self::CountBudget { maximum } => write!(formatter, "asset count exceeds {maximum}"),
            Self::ByteBudget { maximum } => {
                write!(formatter, "asset cache exceeds {maximum} bytes")
            }
            Self::AssetTooLarge { maximum } => write!(formatter, "asset exceeds {maximum} bytes"),
            Self::Scoped(error) => error.fmt(formatter),
            Self::Source(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for AssetError {}

struct DocumentAssets {
    source: Arc<dyn FrozenAssetSource>,
    platform: EndpointPlatform,
    approved_parent: ScopedPath,
    budgets: AssetBudgets,
    total_bytes: usize,
    revoked: bool,
    generation: u64,
    pending_paths: HashSet<ScopedPath>,
    pending_bytes: usize,
    by_id: HashMap<AssetId, Snapshot>,
    by_path: HashMap<ScopedPath, AssetId>,
}

#[derive(Default)]
pub struct AssetMap {
    documents: RwLock<HashMap<DocumentAssetId, DocumentAssets>>,
}

impl AssetMap {
    pub fn create_document(
        &self,
        source: Arc<dyn FrozenAssetSource>,
        platform: EndpointPlatform,
        approved_parent: ScopedPath,
        budgets: AssetBudgets,
    ) -> DocumentAssetId {
        let mut documents = self.documents.write().unwrap_or_else(|e| e.into_inner());
        let id = unique_document_id(&documents);
        documents.insert(
            id.clone(),
            DocumentAssets {
                source,
                platform,
                approved_parent,
                budgets,
                total_bytes: 0,
                revoked: false,
                generation: 1,
                pending_paths: HashSet::new(),
                pending_bytes: 0,
                by_id: HashMap::new(),
                by_path: HashMap::new(),
            },
        );
        id
    }

    pub fn add_bytes(
        &self,
        document: &DocumentAssetId,
        name_hint: &str,
        bytes: Vec<u8>,
    ) -> Result<AssetId, AssetError> {
        let (mime, kind) = mime_for_name(name_hint)?;
        let mut documents = self.documents.write().unwrap_or_else(|e| e.into_inner());
        let grant = documents
            .get_mut(document)
            .ok_or(AssetError::UnknownDocument)?;
        insert_snapshot(grant, Snapshot::new(bytes, mime, kind), None)
    }

    /// Resolves and freezes a relative reference under the parent scope approved at document open.
    /// URL decoding happens exactly once before component validation.
    pub fn add_relative(
        &self,
        document: &DocumentAssetId,
        reference: &str,
    ) -> Result<AssetId, AssetError> {
        self.add_relative_from(document, "", reference)
    }

    /// Resolves a resource relative to an already-approved local asset (for nested CSS).
    pub fn add_relative_from(
        &self,
        document: &DocumentAssetId,
        base_directory: &str,
        reference: &str,
    ) -> Result<AssetId, AssetError> {
        let relative = decode_local_reference(reference)?;
        let (source, path, generation, read_limit, mime, kind) = {
            let mut documents = self.documents.write().unwrap_or_else(|e| e.into_inner());
            let grant = documents
                .get_mut(document)
                .ok_or(AssetError::UnknownDocument)?;
            if grant.revoked {
                return Err(AssetError::Revoked);
            }
            let path = scoped_child(
                &grant.approved_parent,
                base_directory,
                &relative,
                grant.platform,
            )?;
            if let Some(id) = grant.by_path.get(&path) {
                return Ok(id.clone());
            }
            if grant.by_id.len() + grant.pending_paths.len() >= grant.budgets.maximum_assets {
                return Err(AssetError::CountBudget {
                    maximum: grant.budgets.maximum_assets,
                });
            }
            let (mime, kind) = mime_for_name(path.file_name().unwrap_or_default())?;
            if !grant.pending_paths.insert(path.clone()) {
                return Err(AssetError::Source(
                    "asset acquisition is already in progress".into(),
                ));
            }
            let remaining = grant
                .budgets
                .maximum_total_bytes
                .saturating_sub(grant.total_bytes)
                .saturating_sub(grant.pending_bytes);
            if remaining == 0 {
                grant.pending_paths.remove(&path);
                return Err(AssetError::ByteBudget {
                    maximum: grant.budgets.maximum_total_bytes,
                });
            }
            let read_limit = remaining.min(grant.budgets.maximum_asset_bytes);
            grant.pending_bytes = grant.pending_bytes.saturating_add(read_limit);
            (
                grant.source.clone(),
                path,
                grant.generation,
                read_limit,
                mime,
                kind,
            )
        };

        let fetched = source
            .read_frozen(&path, read_limit)
            .and_then(|bytes| Snapshot::from_fetched(bytes, mime, kind));
        let mut documents = self.documents.write().unwrap_or_else(|e| e.into_inner());
        let grant = documents
            .get_mut(document)
            .ok_or(AssetError::UnknownDocument)?;
        grant.pending_paths.remove(&path);
        grant.pending_bytes = grant.pending_bytes.saturating_sub(read_limit);
        if grant.revoked || grant.generation != generation {
            return Err(AssetError::Revoked);
        }
        let snapshot = fetched?;
        insert_snapshot(grant, snapshot, Some(path))
    }

    pub fn get(&self, document: &DocumentAssetId, asset: &AssetId) -> Result<Snapshot, AssetError> {
        let documents = self.documents.read().unwrap_or_else(|e| e.into_inner());
        let grant = documents.get(document).ok_or(AssetError::UnknownDocument)?;
        if grant.revoked {
            return Err(AssetError::Revoked);
        }
        grant
            .by_id
            .get(asset)
            .cloned()
            .ok_or(AssetError::UnknownAsset)
    }

    pub fn revoke(&self, document: &DocumentAssetId) -> bool {
        let mut documents = self.documents.write().unwrap_or_else(|e| e.into_inner());
        let Some(grant) = documents.get_mut(document) else {
            return false;
        };
        grant.revoked = true;
        grant.generation = grant.generation.wrapping_add(1);
        grant.pending_paths.clear();
        grant.pending_bytes = 0;
        grant.by_id.clear();
        grant.by_path.clear();
        grant.total_bytes = 0;
        true
    }

    pub fn remove(&self, document: &DocumentAssetId) -> bool {
        self.documents
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(document)
            .is_some()
    }

    pub fn asset_url(document: &DocumentAssetId, asset: &AssetId) -> String {
        format!("/content/{}/{}", document.as_str(), asset.as_str())
    }
}

fn insert_snapshot(
    grant: &mut DocumentAssets,
    snapshot: Snapshot,
    path: Option<ScopedPath>,
) -> Result<AssetId, AssetError> {
    if grant.revoked {
        return Err(AssetError::Revoked);
    }
    if snapshot.len() > grant.budgets.maximum_asset_bytes {
        return Err(AssetError::AssetTooLarge {
            maximum: grant.budgets.maximum_asset_bytes,
        });
    }
    if grant.by_id.len() >= grant.budgets.maximum_assets {
        return Err(AssetError::CountBudget {
            maximum: grant.budgets.maximum_assets,
        });
    }
    let next_total =
        grant
            .total_bytes
            .checked_add(snapshot.len())
            .ok_or(AssetError::ByteBudget {
                maximum: grant.budgets.maximum_total_bytes,
            })?;
    if next_total > grant.budgets.maximum_total_bytes {
        return Err(AssetError::ByteBudget {
            maximum: grant.budgets.maximum_total_bytes,
        });
    }
    let id = unique_asset_id(&grant.by_id);
    grant.total_bytes = next_total;
    grant.by_id.insert(id.clone(), snapshot);
    if let Some(path) = path {
        grant.by_path.insert(path, id.clone());
    }
    Ok(id)
}

fn unique_document_id(documents: &HashMap<DocumentAssetId, DocumentAssets>) -> DocumentAssetId {
    loop {
        let id = DocumentAssetId(random_text(24));
        if !documents.contains_key(&id) {
            return id;
        }
    }
}

fn unique_asset_id(assets: &HashMap<AssetId, Snapshot>) -> AssetId {
    loop {
        let id = AssetId(random_text(18));
        if !assets.contains_key(&id) {
            return id;
        }
    }
}

fn scoped_child(
    parent: &ScopedPath,
    base_directory: &str,
    relative: &str,
    platform: EndpointPlatform,
) -> Result<ScopedPath, AssetError> {
    if relative.is_empty() || relative.starts_with('/') || relative.starts_with('\\') {
        return Err(AssetError::OutsideScope(relative.to_owned()));
    }
    let parent_len = parent.components().len();
    let mut names = parent.components().map(str::to_owned).collect::<Vec<_>>();
    for name in base_directory.split('/').chain(relative.split('/')) {
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            if names.len() == parent_len {
                return Err(AssetError::OutsideScope(relative.to_owned()));
            }
            names.pop();
            continue;
        }
        if name.starts_with('.') {
            return Err(AssetError::InvalidReference(relative.to_owned()));
        }
        names.push(name.to_owned());
    }
    if names.len() == parent.components().len() {
        return Err(AssetError::InvalidReference(relative.to_owned()));
    }
    ScopedPath::from_names(names, platform, ScopedPath::DEFAULT_MAX_BYTES)
        .map_err(|_| AssetError::OutsideScope(relative.to_owned()))
}

pub(crate) fn decode_local_reference(reference: &str) -> Result<String, AssetError> {
    let reference = reference.split('#').next().unwrap_or_default();
    let reference = reference.split('?').next().unwrap_or_default();
    if reference.is_empty()
        || reference.starts_with("//")
        || reference.contains('\\')
        || has_scheme(reference)
    {
        return Err(AssetError::InvalidReference(reference.to_owned()));
    }
    percent_decode(reference)
}

fn has_scheme(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return false;
    };
    let prefix = &value[..colon];
    !prefix.is_empty()
        && prefix.chars().enumerate().all(|(index, c)| {
            c.is_ascii_alphabetic() || (index > 0 && matches!(c, '+' | '-' | '.'))
        })
}

pub(crate) fn percent_decode(value: &str) -> Result<String, AssetError> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(AssetError::InvalidReference(value.to_owned()));
            }
            let high = hex(bytes[index + 1])
                .ok_or_else(|| AssetError::InvalidReference(value.to_owned()))?;
            let low = hex(bytes[index + 2])
                .ok_or_else(|| AssetError::InvalidReference(value.to_owned()))?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let decoded =
        String::from_utf8(decoded).map_err(|_| AssetError::InvalidReference(value.to_owned()))?;
    if decoded.contains('\0') {
        return Err(AssetError::InvalidReference(value.to_owned()));
    }
    Ok(decoded)
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn mime_for_name(name: &str) -> Result<(&'static str, AssetKind), AssetError> {
    let extension = name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let value = match extension.as_str() {
        "html" | "htm" => ("text/html; charset=utf-8", AssetKind::Html),
        "md" | "markdown" => ("text/markdown; charset=utf-8", AssetKind::Markdown),
        "css" => ("text/css; charset=utf-8", AssetKind::Css),
        "js" | "mjs" => ("text/javascript; charset=utf-8", AssetKind::Script),
        "png" => ("image/png", AssetKind::Image),
        "jpg" | "jpeg" => ("image/jpeg", AssetKind::Image),
        "gif" => ("image/gif", AssetKind::Image),
        "webp" => ("image/webp", AssetKind::Image),
        "avif" => ("image/avif", AssetKind::Image),
        "svg" => ("image/svg+xml", AssetKind::Image),
        "ico" => ("image/x-icon", AssetKind::Image),
        "mp3" => ("audio/mpeg", AssetKind::Audio),
        "wav" => ("audio/wav", AssetKind::Audio),
        "ogg" | "oga" => ("audio/ogg", AssetKind::Audio),
        "flac" => ("audio/flac", AssetKind::Audio),
        "mp4" | "m4v" => ("video/mp4", AssetKind::Video),
        "webm" => ("video/webm", AssetKind::Video),
        "ogv" => ("video/ogg", AssetKind::Video),
        "woff" => ("font/woff", AssetKind::Font),
        "woff2" => ("font/woff2", AssetKind::Font),
        "ttf" => ("font/ttf", AssetKind::Font),
        "otf" => ("font/otf", AssetKind::Font),
        "pdf" => ("application/pdf", AssetKind::Pdf),
        "txt" => ("text/plain; charset=utf-8", AssetKind::Text),
        _ => return Err(AssetError::UnsupportedType(name.to_owned())),
    };
    Ok(value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceKind {
    Image,
    Style,
    Script,
    Media,
    Font,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredReference {
    pub original: String,
    pub destination: String,
    pub base_directory: String,
    pub kind: ReferenceKind,
    pub rewritten: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockedReference {
    pub reference: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryReport {
    pub allowed: Vec<DiscoveredReference>,
    pub external: Vec<String>,
    pub blocked: Vec<BlockedReference>,
}

impl DiscoveryReport {
    /// Builds the exact root-document rewrite map. Nested references retain their containing base
    /// in `allowed` for rewriting while that containing asset is materialized.
    pub fn root_reference_map(&self) -> super::markdown::ReferenceMap {
        let mut references = super::markdown::ReferenceMap::default();
        for item in self
            .allowed
            .iter()
            .filter(|item| item.base_directory.is_empty())
        {
            if let Some(rewritten) = &item.rewritten {
                references.insert(item.original.clone(), rewritten.clone());
                references.insert(item.destination.clone(), rewritten.clone());
            }
        }
        references
    }
}

/// Discovers explicit references and freezes them. CSS imports/URLs are followed only through
/// already-granted CSS snapshots, with cycle, depth, and total-count bounds.
pub fn discover_preview_assets(
    map: &AssetMap,
    document: &DocumentAssetId,
    source: &str,
    source_kind: AssetKind,
    maximum_depth: usize,
) -> DiscoveryReport {
    let mut report = DiscoveryReport::default();
    let initial = match source_kind {
        AssetKind::Markdown => markdown_references(source),
        AssetKind::Html => html_references(source),
        AssetKind::Css => css_references(source),
        _ => Vec::new(),
    };
    let mut queue: VecDeque<_> = initial
        .into_iter()
        .map(|item| (item, String::new(), 0usize))
        .collect();
    let mut seen_external = HashSet::new();
    let mut traversed_styles = HashSet::new();
    while let Some(((reference, kind), base_directory, depth)) = queue.pop_front() {
        if is_external(&reference) {
            if seen_external.insert(reference.clone()) {
                report.external.push(reference);
            }
            continue;
        }
        let discovery_key = resolved_relative(&base_directory, &reference)
            .unwrap_or_else(|| format!("{base_directory}\0{reference}"));
        if kind == ReferenceKind::Style && depth > 0 && traversed_styles.contains(&discovery_key) {
            continue;
        }
        if depth > maximum_depth {
            report.blocked.push(BlockedReference {
                reference,
                reason: "resource discovery depth limit exceeded".into(),
            });
            continue;
        }
        match map.add_relative_from(document, &base_directory, &reference) {
            Ok(id) => {
                let rewritten = AssetMap::asset_url(document, &id);
                report.allowed.push(DiscoveredReference {
                    original: reference.clone(),
                    destination: decode_local_reference(&reference)
                        .unwrap_or_else(|_| reference.clone()),
                    base_directory: base_directory.clone(),
                    kind,
                    rewritten: Some(rewritten),
                });
                if kind == ReferenceKind::Style
                    && depth < maximum_depth
                    && traversed_styles.insert(discovery_key)
                {
                    if let Ok(snapshot) = map.get(document, &id) {
                        if let Ok(bytes) = snapshot.read_all() {
                            if let Ok(css) = std::str::from_utf8(&bytes) {
                                let nested_base = resolved_relative(&base_directory, &reference)
                                    .and_then(|path| {
                                        path.rsplit_once('/')
                                            .map(|(parent, _)| parent.to_owned())
                                            .or(Some(String::new()))
                                    })
                                    .unwrap_or_default();
                                queue.extend(
                                    css_references(css)
                                        .into_iter()
                                        .map(|item| (item, nested_base.clone(), depth + 1)),
                                );
                            }
                        }
                    }
                }
            }
            Err(error) => report.blocked.push(BlockedReference {
                reference,
                reason: error.to_string(),
            }),
        }
    }
    report
}

pub(crate) fn resolved_relative(base_directory: &str, reference: &str) -> Option<String> {
    let reference = decode_local_reference(reference).ok()?;
    let mut components = Vec::new();
    for component in base_directory.split('/').chain(reference.split('/')) {
        match component {
            "" | "." => {}
            ".." => {
                components.pop()?;
            }
            name => components.push(name),
        }
    }
    Some(components.join("/"))
}

fn is_external(reference: &str) -> bool {
    let lower = reference.trim_start().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn markdown_references(source: &str) -> Vec<(String, ReferenceKind)> {
    let mut references = crate::file_web::markdown::reference_destinations(source)
        .into_iter()
        .map(|(destination, image)| {
            (
                destination,
                if image {
                    ReferenceKind::Image
                } else {
                    ReferenceKind::Other
                },
            )
        })
        .collect::<Vec<_>>();
    let raw_html = crate::file_web::markdown::raw_html_reference_source(source);
    references.extend(
        crate::file_web::wiring::asset_wiring::html_reference_destinations(&raw_html)
            .into_iter()
            .map(|destination| {
                let kind = local_reference_kind(&destination);
                (destination, kind)
            }),
    );
    references
}

fn html_references(source: &str) -> Vec<(String, ReferenceKind)> {
    crate::file_web::wiring::asset_wiring::html_reference_destinations(source)
        .into_iter()
        .map(|destination| {
            let kind = local_reference_kind(&destination);
            (destination, kind)
        })
        .collect()
}

fn local_reference_kind(value: &str) -> ReferenceKind {
    if decode_local_reference(value)
        .ok()
        .is_some_and(|path| path.to_ascii_lowercase().ends_with(".css"))
    {
        ReferenceKind::Style
    } else {
        ReferenceKind::Other
    }
}

fn css_references(source: &str) -> Vec<(String, ReferenceKind)> {
    crate::file_web::wiring::asset_wiring::css_reference_destinations(source)
        .into_iter()
        .filter(|value| !value.is_empty() && !value.starts_with("data:") && !value.starts_with('#'))
        .map(|value| {
            let kind = local_reference_kind(&value);
            (value, kind)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{mpsc, Mutex};
    use std::thread;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    fn budgets(bytes: usize) -> AssetBudgets {
        AssetBudgets {
            maximum_assets: 8,
            maximum_total_bytes: bytes,
            maximum_asset_bytes: bytes,
        }
    }

    #[test]
    fn local_grants_refuse_escape_links_unknown_ids_and_cross_document_assets() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("docs")).unwrap();
        fs::write(root.path().join("docs/pic.png"), b"picture").unwrap();
        fs::write(root.path().join("outside.png"), b"secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../outside.png", root.path().join("docs/link.png")).unwrap();

        let map = AssetMap::default();
        let source = Arc::new(LocalAssetSource::open(root.path()).unwrap());
        let parent = ScopedPath::from_names(["docs"], EndpointPlatform::Unix, 100).unwrap();
        let one = map.create_document(
            source.clone(),
            EndpointPlatform::Unix,
            parent.clone(),
            budgets(100),
        );
        let two = map.create_document(source, EndpointPlatform::Unix, parent, budgets(100));
        let asset = map.add_relative(&one, "pic.png").unwrap();
        assert!(matches!(
            map.add_relative(&one, "../outside.png"),
            Err(AssetError::OutsideScope(_))
        ));
        #[cfg(unix)]
        assert!(matches!(
            map.add_relative(&one, "link.png"),
            Err(AssetError::Scoped(ScopedFsError::Link { .. }))
        ));
        assert!(matches!(
            map.get(&one, &AssetId("unknown".into())),
            Err(AssetError::UnknownAsset)
        ));
        assert!(matches!(
            map.get(&two, &asset),
            Err(AssetError::UnknownAsset)
        ));
    }

    #[test]
    fn budgets_are_checked_before_new_authority_is_installed() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("large.png"), b"12345").unwrap();
        let map = AssetMap::default();
        let document = map.create_document(
            Arc::new(LocalAssetSource::open(root.path()).unwrap()),
            EndpointPlatform::Unix,
            ScopedPath::root(),
            budgets(4),
        );
        assert!(matches!(
            map.add_relative(&document, "large.png"),
            Err(AssetError::Scoped(ScopedFsError::ReadLimit { limit: 4 }))
        ));
        assert!(matches!(
            map.get(&document, &AssetId("anything".into())),
            Err(AssetError::UnknownAsset)
        ));
    }

    #[test]
    fn snapshots_do_not_change_after_source_mutation_and_revoke_removes_access() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("image.png"), b"old").unwrap();
        let map = AssetMap::default();
        let document = map.create_document(
            Arc::new(LocalAssetSource::open(root.path()).unwrap()),
            EndpointPlatform::Unix,
            ScopedPath::root(),
            budgets(100),
        );
        let asset = map.add_relative(&document, "image.png").unwrap();
        let first = map.get(&document, &asset).unwrap().read_all().unwrap();
        fs::write(root.path().join("image.png"), b"new bytes").unwrap();
        assert_eq!(first, b"old");
        assert_eq!(
            map.get(&document, &asset).unwrap().read_all().unwrap(),
            b"old"
        );
        assert!(map.revoke(&document));
        assert!(matches!(
            map.get(&document, &asset),
            Err(AssetError::Revoked)
        ));
    }

    struct BlockingSource {
        entered: Mutex<Option<mpsc::SyncSender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl FrozenAssetSource for BlockingSource {
        fn read_frozen(&self, _path: &ScopedPath, _limit: usize) -> Result<Vec<u8>, AssetError> {
            if let Some(entered) = self.entered.lock().unwrap().take() {
                entered.send(()).unwrap();
            }
            self.release.lock().unwrap().recv().unwrap();
            Ok(b"image".to_vec())
        }
    }

    #[test]
    fn acquisition_does_not_hold_the_map_lock_and_revocation_wins() {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let map = Arc::new(AssetMap::default());
        let document = map.create_document(
            Arc::new(BlockingSource {
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(release_rx),
            }),
            EndpointPlatform::Unix,
            ScopedPath::root(),
            budgets(100),
        );
        let worker_map = map.clone();
        let worker_document = document.clone();
        let worker = thread::spawn(move || worker_map.add_relative(&worker_document, "image.png"));
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(map.revoke(&document), "revoke must not wait for source I/O");
        release_tx.send(()).unwrap();
        assert!(matches!(worker.join().unwrap(), Err(AssetError::Revoked)));
    }

    #[test]
    fn visible_urls_are_opaque_and_preserve_encoded_non_ascii_names() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("图 片.png"), b"png").unwrap();
        let map = AssetMap::default();
        let document = map.create_document(
            Arc::new(LocalAssetSource::open(root.path()).unwrap()),
            EndpointPlatform::Unix,
            ScopedPath::root(),
            budgets(100),
        );
        let asset = map
            .add_relative(&document, "%E5%9B%BE%20%E7%89%87.png")
            .unwrap();
        let url = AssetMap::asset_url(&document, &asset);
        assert!(!url.contains("图"));
        assert!(!url.contains(root.path().to_string_lossy().as_ref()));
        assert!(!url.contains("token"));
    }

    #[test]
    fn discovery_finds_md_html_and_bounded_css_without_base_scope_changes() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("styles")).unwrap();
        for (name, bytes) in [
            ("pic.png", b"pic".as_slice()),
            ("app.js", b"js"),
            ("movie.mp4", b"media"),
            (
                "styles/a.css",
                b"@import 'b.css'; .x{background:url(../pic.png)}",
            ),
            ("styles/b.css", b"@import 'a.css';"),
        ] {
            fs::write(root.path().join(name), bytes).unwrap();
        }
        let map = AssetMap::default();
        let document = map.create_document(
            Arc::new(LocalAssetSource::open(root.path()).unwrap()),
            EndpointPlatform::Unix,
            ScopedPath::root(),
            AssetBudgets {
                maximum_assets: 16,
                maximum_total_bytes: 1000,
                maximum_asset_bytes: 100,
            },
        );
        let md = discover_preview_assets(&map, &document, "![x](pic.png)", AssetKind::Markdown, 8);
        assert_eq!(md.allowed.len(), 1);
        let html = discover_preview_assets(
            &map,
            &document,
            "<base href='../'><link rel='stylesheet' href='styles/a.css'><script src='app.js'></script><video src='movie.mp4'></video><img src='../no.png'><img src='.secret.png'><img src='file:///etc/passwd'><img src='unknown.json'><img src='https://example.test/x.png'>",
            AssetKind::Html,
            8,
        );
        assert!(html
            .allowed
            .iter()
            .any(|item| item.original == "styles/a.css"));
        assert!(html.allowed.iter().any(|item| item.original == "app.js"));
        assert!(html.allowed.iter().any(|item| item.original == "movie.mp4"));
        assert!(html
            .blocked
            .iter()
            .any(|item| item.reference == "../no.png"));
        assert!(html
            .blocked
            .iter()
            .any(|item| item.reference == ".secret.png"));
        assert!(html
            .blocked
            .iter()
            .any(|item| item.reference == "file:///etc/passwd"));
        assert!(html
            .blocked
            .iter()
            .any(|item| item.reference == "unknown.json"));
        assert!(html
            .allowed
            .iter()
            .any(|item| item.original == "../pic.png"));
        assert_eq!(html.external, vec!["https://example.test/x.png"]);
        assert!(html.allowed.len() <= 5, "CSS cycle must terminate");

        fs::write(
            root.path().join("styles/url-import.css"),
            b"@import url(b.css);",
        )
        .unwrap();
        let imported = discover_preview_assets(
            &map,
            &document,
            "<link rel='stylesheet' href='styles/url-import.css'>",
            AssetKind::Html,
            8,
        );
        assert!(imported
            .allowed
            .iter()
            .any(|item| item.original == "b.css" && item.kind == ReferenceKind::Style));

        let fenced = discover_preview_assets(
            &map,
            &document,
            "```markdown\n![example](missing.png)\n```\n![real](pic.png \"title\")",
            AssetKind::Markdown,
            8,
        );
        assert!(!fenced
            .blocked
            .iter()
            .any(|item| item.reference == "missing.png"));
        assert!(fenced.allowed.iter().any(|item| item.original == "pic.png"));
        let rendered = super::super::markdown::render_markdown(
            "![real](pic.png \"title\")",
            &fenced.root_reference_map(),
        )
        .unwrap();
        assert!(rendered.contains("src=\"/content/"), "{rendered}");
    }

    #[test]
    fn unknown_browser_paths_never_enlarge_a_grant() {
        let map = AssetMap::default();
        assert!(matches!(
            map.get(
                &DocumentAssetId("browser-path".into()),
                &AssetId("new-file".into())
            ),
            Err(AssetError::UnknownDocument)
        ));
    }
}
