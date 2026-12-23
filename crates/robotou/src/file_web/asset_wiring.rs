//! Assembly of document-scoped asset grants and isolated content listeners.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};

use crate::file_web::assets::{
    discover_preview_assets, AssetBudgets, AssetKind, AssetMap, DiscoveryReport, LocalAssetSource,
    DEFAULT_DISCOVERY_DEPTH,
};
use crate::file_web::content::{ContentRequest, ContentResponder, OriginProfile};
use crate::file_web::session::{ContentGrant, PreviewResources};
use crate::web_local::{ConnectionLimits, HttpResponse, LoopbackServer, ResponsePolicy};

const PROCESS_PREVIEW_LIMIT: usize = 4;
// Four live documents may each retain their old 256-MiB grant while one bounded replacement is
// prepared. Promotion releases the old lease immediately after successful publication.
const PROCESS_PREVIEW_BYTES: usize = 2 * 1024 * 1024 * 1024;
const PREVIEW_RESERVATION_BYTES: usize = 256 * 1024 * 1024;
static ACTIVE_PREVIEWS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_REPLACEMENTS: AtomicUsize = AtomicUsize::new(0);
static RESERVED_PREVIEW_BYTES: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct PreparedPreview {
    pub grant: ContentGrant,
    pub lease: PreviewLease,
    pub viewer_url: String,
    pub allowed: usize,
    pub blocked_count: usize,
    pub blocked: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct PreviewLease(Arc<dyn PreviewResources>);

impl PreviewLease {
    pub(crate) fn release(&self) {
        self.0.release();
    }

    pub(crate) fn promote_replacement(&self) {
        self.0.promote_replacement();
    }
}

pub(crate) struct PreviewInput<'a> {
    pub source_reader: Arc<dyn crate::file_web::assets::FrozenAssetSource>,
    pub platform: EndpointPlatform,
    pub approved_parent: ScopedPath,
    pub name: &'a str,
    pub source: &'a [u8],
    pub source_kind: AssetKind,
    pub control_origin: &'a str,
    pub profile: OriginProfile,
}

struct ContentResources {
    server: Mutex<Option<LoopbackServer>>,
    assets: Arc<AssetMap>,
    document: crate::file_web::assets::DocumentAssetId,
    reservation: Mutex<ReservationClass>,
    released: AtomicBool,
}

impl Drop for ContentResources {
    fn drop(&mut self) {
        PreviewResources::release(self);
    }
}

impl PreviewResources for ContentResources {
    fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        self.assets.revoke(&self.document);
        self.assets.remove(&self.document);
        if let Some(mut server) = self
            .server
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            // Revocation is synchronous; socket shutdown/reaping must not stall the App thread.
            std::thread::spawn(move || server.shutdown());
        }
        match *self
            .reservation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            ReservationClass::Document => {
                ACTIVE_PREVIEWS.fetch_sub(1, Ordering::AcqRel);
                RESERVED_PREVIEW_BYTES.fetch_sub(PREVIEW_RESERVATION_BYTES, Ordering::AcqRel);
            }
            ReservationClass::Replacement => {
                ACTIVE_REPLACEMENTS.fetch_sub(1, Ordering::AcqRel);
                RESERVED_PREVIEW_BYTES.fetch_sub(PREVIEW_RESERVATION_BYTES, Ordering::AcqRel);
            }
        }
    }

    fn promote_replacement(&self) {
        let mut reservation = self
            .reservation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if matches!(*reservation, ReservationClass::Replacement)
            && !self.released.load(Ordering::Acquire)
        {
            ACTIVE_REPLACEMENTS.fetch_sub(1, Ordering::AcqRel);
            ACTIVE_PREVIEWS.fetch_add(1, Ordering::AcqRel);
            *reservation = ReservationClass::Document;
        }
    }
}

#[derive(Clone, Copy)]
enum ReservationClass {
    Document,
    Replacement,
}

struct ProcessPreviewReservation {
    class: ReservationClass,
    committed: bool,
}

impl ProcessPreviewReservation {
    fn acquire(class: ReservationClass) -> Result<Self, String> {
        let active = match class {
            ReservationClass::Document => &ACTIVE_PREVIEWS,
            ReservationClass::Replacement => &ACTIVE_REPLACEMENTS,
        };
        let previews = active.fetch_add(1, Ordering::AcqRel);
        if previews >= PROCESS_PREVIEW_LIMIT {
            active.fetch_sub(1, Ordering::AcqRel);
            return Err(match class {
                ReservationClass::Document => "too many isolated previews are active",
                ReservationClass::Replacement => "too many preview replacements are running",
            }
            .into());
        }
        let reserved =
            RESERVED_PREVIEW_BYTES.fetch_add(PREVIEW_RESERVATION_BYTES, Ordering::AcqRel);
        if reserved.saturating_add(PREVIEW_RESERVATION_BYTES) > PROCESS_PREVIEW_BYTES {
            RESERVED_PREVIEW_BYTES.fetch_sub(PREVIEW_RESERVATION_BYTES, Ordering::AcqRel);
            active.fetch_sub(1, Ordering::AcqRel);
            return Err("the process-wide preview job byte budget is exhausted".into());
        }
        Ok(Self {
            class,
            committed: false,
        })
    }
}

impl Drop for ProcessPreviewReservation {
    fn drop(&mut self) {
        if !self.committed {
            match self.class {
                ReservationClass::Document => {
                    ACTIVE_PREVIEWS.fetch_sub(1, Ordering::AcqRel);
                    RESERVED_PREVIEW_BYTES.fetch_sub(PREVIEW_RESERVATION_BYTES, Ordering::AcqRel);
                }
                ReservationClass::Replacement => {
                    ACTIVE_REPLACEMENTS.fetch_sub(1, Ordering::AcqRel);
                    RESERVED_PREVIEW_BYTES.fetch_sub(PREVIEW_RESERVATION_BYTES, Ordering::AcqRel);
                }
            }
        }
    }
}

pub(crate) fn prepare_local_preview(
    workspace_root: &Path,
    path: &Path,
    source: &[u8],
    source_kind: AssetKind,
    control_origin: &str,
    profile: OriginProfile,
) -> Result<PreparedPreview, String> {
    prepare_local_preview_with_class(
        workspace_root,
        path,
        source,
        source_kind,
        control_origin,
        profile,
        ReservationClass::Document,
    )
}

pub(crate) fn prepare_local_preview_replacement(
    workspace_root: &Path,
    path: &Path,
    source: &[u8],
    source_kind: AssetKind,
    control_origin: &str,
    profile: OriginProfile,
) -> Result<PreparedPreview, String> {
    prepare_local_preview_with_class(
        workspace_root,
        path,
        source,
        source_kind,
        control_origin,
        profile,
        ReservationClass::Replacement,
    )
}

fn prepare_local_preview_with_class(
    workspace_root: &Path,
    path: &Path,
    source: &[u8],
    source_kind: AssetKind,
    control_origin: &str,
    profile: OriginProfile,
    class: ReservationClass,
) -> Result<PreparedPreview, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "preview path has no parent".to_string())?;
    let relative_parent = parent
        .strip_prefix(workspace_root)
        .map_err(|_| "preview file is outside the workspace".to_string())?;
    let platform = local_platform();
    let approved_parent = ScopedPath::parse(relative_parent, platform)
        .map_err(|error| format!("invalid preview path: {error}"))?;
    let source_reader = Arc::new(
        LocalAssetSource::open(workspace_root)
            .map_err(|error| format!("cannot confine preview assets: {error}"))?,
    );
    prepare_preview_with_class(
        PreviewInput {
            source_reader,
            platform,
            approved_parent,
            name: path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("preview.bin"),
            source,
            source_kind,
            control_origin,
            profile,
        },
        class,
    )
}

pub(crate) fn prepare_preview(input: PreviewInput<'_>) -> Result<PreparedPreview, String> {
    prepare_preview_with_class(input, ReservationClass::Document)
}

pub(crate) fn prepare_preview_replacement(
    input: PreviewInput<'_>,
) -> Result<PreparedPreview, String> {
    prepare_preview_with_class(input, ReservationClass::Replacement)
}

fn prepare_preview_with_class(
    input: PreviewInput<'_>,
    class: ReservationClass,
) -> Result<PreparedPreview, String> {
    let mut process_reservation = ProcessPreviewReservation::acquire(class)?;
    let PreviewInput {
        source_reader,
        platform,
        approved_parent,
        name,
        source,
        source_kind,
        control_origin,
        profile,
    } = input;
    let assets = Arc::new(AssetMap::default());
    let document = assets.create_document(
        source_reader,
        platform,
        approved_parent,
        AssetBudgets {
            maximum_assets: crate::file_web::assets::DEFAULT_ASSET_COUNT,
            maximum_total_bytes: PREVIEW_RESERVATION_BYTES,
            maximum_asset_bytes: crate::file_web::assets::DEFAULT_SINGLE_ASSET_BYTES,
        },
    );

    let mut report = DiscoveryReport::default();
    let body = match source_kind {
        AssetKind::Markdown | AssetKind::Html => {
            let text = std::str::from_utf8(source)
                .map_err(|_| "preview source is not valid UTF-8".to_string())?;
            report = discover_preview_assets(
                &assets,
                &document,
                text,
                source_kind,
                DEFAULT_DISCOVERY_DEPTH,
            );
            let stylesheet_urls = rewrite_stylesheets(&assets, &document, &report)?;
            if source_kind == AssetKind::Markdown {
                let raw_html_rewritten =
                    rewrite_markdown_root_references(text, &report, &stylesheet_urls);
                crate::file_web::markdown::render_markdown(
                    &raw_html_rewritten,
                    &report.root_reference_map(),
                )
                .map_err(|error| format!("cannot render Markdown: {error:?}"))?
                .into_bytes()
            } else {
                rewrite_root_references(text, &report, &stylesheet_urls).into_bytes()
            }
        }
        _ => source.to_vec(),
    };
    let root_name = match source_kind {
        AssetKind::Markdown => "preview.html",
        AssetKind::Pdf => "preview.pdf",
        _ => name,
    };
    let root = assets
        .add_bytes(&document, root_name, body)
        .map_err(|error| format!("cannot grant preview content: {error}"))?;

    let responder_slot = Arc::new(RwLock::new(None::<ContentResponder>));
    let expected_authority = Arc::new(RwLock::new(None::<String>));
    let admitted = Arc::clone(&responder_slot);
    let admitted_authority = Arc::clone(&expected_authority);
    let dispatched = Arc::clone(&responder_slot);
    let server = LoopbackServer::start(
        ConnectionLimits::default(),
        Arc::new(move |request| {
            if request.method != "GET" && request.method != "HEAD" {
                return Err(HttpResponse::text(405, "method not allowed"));
            }
            if request.target.contains('?') || !request.target.starts_with("/content/") {
                return Err(HttpResponse::text(404, "content not found"));
            }
            let expected = admitted_authority
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if expected.as_deref() != request.header("host") {
                return Err(HttpResponse::text(421, "wrong preview authority"));
            }
            if request
                .header("content-length")
                .is_some_and(|value| value.trim() != "0")
                || request.header("transfer-encoding").is_some()
            {
                return Err(HttpResponse::text(400, "content requests have no body"));
            }
            if admitted
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .is_none()
            {
                return Err(HttpResponse::text(503, "preview is starting"));
            }
            Ok(())
        }),
        Arc::new(move |request| {
            let host = request.header("host").unwrap_or_default().to_string();
            let range = request.header("range").map(str::to_owned);
            let response = dispatched
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .map(|responder| {
                    responder.handle(&ContentRequest {
                        method: request.method.clone(),
                        host,
                        path: request.target.clone(),
                        range,
                    })
                });
            match response {
                Some(response) => to_http_response(response, profile),
                None => HttpResponse::text(503, "preview is starting"),
            }
        }),
    )
    .map_err(|error| format!("cannot start isolated content preview: {error}"))?;
    let authority = server.addr().to_string();
    *expected_authority
        .write()
        .unwrap_or_else(|error| error.into_inner()) = Some(authority.clone());
    *responder_slot
        .write()
        .unwrap_or_else(|error| error.into_inner()) = Some(ContentResponder::new(
        Arc::clone(&assets),
        authority.clone(),
        control_origin,
        profile,
    ));
    let origin = format!("http://{authority}");
    let viewer_url = format!("{origin}{}", AssetMap::asset_url(&document, &root));
    let resources: Arc<dyn PreviewResources> = Arc::new(ContentResources {
        server: Mutex::new(Some(server)),
        assets,
        document,
        reservation: Mutex::new(class),
        released: AtomicBool::new(false),
    });
    process_reservation.committed = true;
    let grant = ContentGrant::new(origin, Arc::clone(&resources));
    let allowed = report.allowed.len();
    let blocked_count = report.blocked.len();
    Ok(PreparedPreview {
        grant,
        lease: PreviewLease(resources),
        viewer_url,
        allowed,
        blocked_count,
        blocked: report
            .blocked
            .into_iter()
            .map(|blocked| format!("{}: {}", blocked.reference, blocked.reason))
            .take(64)
            .collect(),
    })
}

fn local_platform() -> EndpointPlatform {
    if cfg!(windows) {
        EndpointPlatform::Windows
    } else {
        EndpointPlatform::Unix
    }
}

fn rewrite_stylesheets(
    assets: &AssetMap,
    document: &crate::file_web::assets::DocumentAssetId,
    report: &DiscoveryReport,
) -> Result<HashMap<String, String>, String> {
    let granted_urls = report
        .allowed
        .iter()
        .filter_map(|reference| {
            let path = resolved_path(&reference.base_directory, &reference.original)?;
            Some((path, reference.rewritten.clone()?))
        })
        .collect::<HashMap<_, _>>();
    let mut styles = report
        .allowed
        .iter()
        .filter(|reference| reference.kind == crate::file_web::assets::ReferenceKind::Style)
        .filter_map(|reference| {
            resolved_path(&reference.base_directory, &reference.original)
                .map(|path| (path, reference))
        })
        .collect::<Vec<_>>();
    let mut rewritten_urls = HashMap::new();
    while !styles.is_empty() {
        let ready = styles.iter().position(|(path, reference)| {
            let base = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            let Some(original_url) = reference.rewritten.as_deref() else {
                return true;
            };
            let Some(asset_text) = original_url.rsplit('/').next() else {
                return true;
            };
            let asset = crate::file_web::assets::AssetId::from_opaque(asset_text.to_owned());
            let Ok(snapshot) = assets.get(document, &asset) else {
                return true;
            };
            let Ok(bytes) = snapshot.read_all() else {
                return true;
            };
            let Ok(css) = std::str::from_utf8(&bytes) else {
                return true;
            };
            css_reference_spans(css).into_iter().all(|reference| {
                let Some(target) = resolved_path(base, &reference.destination) else {
                    return true;
                };
                target == *path
                    || !styles.iter().any(|(pending, _)| pending == &target)
                    || rewritten_urls.contains_key(&target)
            })
        });
        // Cycles retain their already-confined immutable grant for the cyclic edge. Every acyclic
        // dependency is rewritten first, regardless of directory depth or discovery order.
        let index = ready.unwrap_or(0);
        let (path, reference) = styles.remove(index);
        let Some(original_url) = reference.rewritten.as_deref() else {
            continue;
        };
        let Some(asset_text) = original_url.rsplit('/').next() else {
            continue;
        };
        let asset = crate::file_web::assets::AssetId::from_opaque(asset_text.to_owned());
        let snapshot = assets
            .get(document, &asset)
            .map_err(|error| format!("cannot read granted stylesheet: {error}"))?;
        let bytes = snapshot
            .read_all()
            .map_err(|error| format!("cannot read granted stylesheet: {error}"))?;
        let css = std::str::from_utf8(&bytes)
            .map_err(|_| format!("stylesheet {path} is not valid UTF-8"))?;
        let base = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        let rewritten = rewrite_spans(css, css_reference_spans(css), |destination| {
            let target = resolved_path(base, destination)?;
            rewritten_urls
                .get(&target)
                .cloned()
                .or_else(|| granted_urls.get(&target).cloned())
        });
        let id = assets
            .add_bytes(document, &path, rewritten.into_bytes())
            .map_err(|error| format!("cannot grant rewritten stylesheet: {error}"))?;
        rewritten_urls.insert(path, AssetMap::asset_url(document, &id));
    }
    Ok(rewritten_urls)
}

#[derive(Debug, Clone)]
struct ReferenceSpan {
    script_src: bool,
    start: usize,
    end: usize,
    destination: String,
}

pub(crate) fn rewrite_preview_assets(
    source: &str,
    css: bool,
    replace: impl FnMut(&str, bool) -> Option<String>,
) -> String {
    let spans = if css {
        css_reference_spans(source)
    } else {
        html_reference_spans(source)
    };
    rewrite_typed_spans(source, spans, replace)
}

fn rewrite_spans(
    source: &str,
    spans: Vec<ReferenceSpan>,
    mut replacement: impl FnMut(&str) -> Option<String>,
) -> String {
    rewrite_typed_spans(source, spans, |url, _| replacement(url))
}

fn rewrite_typed_spans(
    source: &str,
    mut spans: Vec<ReferenceSpan>,
    mut replacement: impl FnMut(&str, bool) -> Option<String>,
) -> String {
    spans.sort_by_key(|span| span.start);
    let mut output = String::with_capacity(source.len());
    let mut cursor = 0;
    for span in spans {
        if span.start < cursor || span.end > source.len() {
            continue;
        }
        output.push_str(&source[cursor..span.start]);
        if let Some(value) = replacement(&span.destination, span.script_src) {
            output.push_str(&value);
        } else {
            output.push_str(&source[span.start..span.end]);
        }
        cursor = span.end;
    }
    output.push_str(&source[cursor..]);
    output
}

pub(crate) fn css_reference_destinations(source: &str) -> Vec<String> {
    css_reference_spans(source)
        .into_iter()
        .map(|span| span.destination)
        .collect()
}

fn css_reference_spans(source: &str) -> Vec<ReferenceSpan> {
    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index..].starts_with(b"/*") {
            index = source[index + 2..]
                .find("*/")
                .map_or(bytes.len(), |end| index + 4 + end);
            continue;
        }
        if matches!(bytes[index], b'\'' | b'"') {
            index = skip_quoted(bytes, index);
            continue;
        }
        if starts_ascii_case(&bytes[index..], b"url") {
            let mut open = index + 3;
            while open < bytes.len() && bytes[open].is_ascii_whitespace() {
                open += 1;
            }
            if bytes.get(open) == Some(&b'(') {
                let mut start = open + 1;
                while start < bytes.len() && bytes[start].is_ascii_whitespace() {
                    start += 1;
                }
                let quote = bytes
                    .get(start)
                    .copied()
                    .filter(|byte| matches!(byte, b'\'' | b'"'));
                if quote.is_some() {
                    start += 1;
                }
                let mut end = start;
                while end < bytes.len()
                    && quote.map_or(bytes[end] != b')', |quote| bytes[end] != quote)
                {
                    end += 1;
                }
                if end > start {
                    spans.push(ReferenceSpan {
                        script_src: false,
                        start,
                        end,
                        destination: source[start..end].trim().to_owned(),
                    });
                }
                index = end.saturating_add(1);
                continue;
            }
        }
        if starts_ascii_case(&bytes[index..], b"@import") {
            let mut start = index + 7;
            while start < bytes.len() && bytes[start].is_ascii_whitespace() {
                start += 1;
            }
            if matches!(bytes.get(start), Some(b'\'' | b'"')) {
                let quote = bytes[start];
                start += 1;
                let mut end = start;
                while end < bytes.len() && bytes[end] != quote {
                    end += 1;
                }
                if end > start {
                    spans.push(ReferenceSpan {
                        script_src: false,
                        start,
                        end,
                        destination: source[start..end].to_owned(),
                    });
                }
                index = end.saturating_add(1);
                continue;
            }
        }
        index += 1;
    }
    spans
}

fn skip_quoted(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index = index.saturating_add(2);
        } else if bytes[index] == quote {
            return index + 1;
        } else {
            index += 1;
        }
    }
    bytes.len()
}

fn starts_ascii_case(source: &[u8], expected: &[u8]) -> bool {
    source.len() >= expected.len() && source[..expected.len()].eq_ignore_ascii_case(expected)
}

fn root_reference_urls(
    report: &DiscoveryReport,
    stylesheet_urls: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut urls = HashMap::new();
    for reference in report
        .allowed
        .iter()
        .filter(|reference| reference.base_directory.is_empty())
    {
        let resolved = resolved_path(&reference.base_directory, &reference.original);
        let Some(url) = resolved
            .as_ref()
            .and_then(|path| stylesheet_urls.get(path))
            .or(reference.rewritten.as_ref())
        else {
            continue;
        };
        urls.insert(reference.original.clone(), url.clone());
        urls.insert(reference.destination.clone(), url.clone());
    }
    urls
}

fn rewrite_markdown_root_references(
    source: &str,
    report: &DiscoveryReport,
    stylesheet_urls: &HashMap<String, String>,
) -> String {
    let references = root_reference_urls(report, stylesheet_urls);
    let masked = crate::file_web::markdown::raw_html_reference_source(source);
    rewrite_spans(source, html_reference_spans(&masked), |destination| {
        references.get(destination).cloned()
    })
}

fn rewrite_root_references(
    source: &str,
    report: &DiscoveryReport,
    stylesheet_urls: &HashMap<String, String>,
) -> String {
    let references = root_reference_urls(report, stylesheet_urls);
    rewrite_spans(source, html_reference_spans(source), |destination| {
        references.get(destination).cloned()
    })
}

pub(crate) fn html_reference_destinations(source: &str) -> Vec<String> {
    html_reference_spans(source)
        .into_iter()
        .map(|span| span.destination)
        .collect()
}

fn html_reference_spans(source: &str) -> Vec<ReferenceSpan> {
    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let Some(relative) = source[index..].find('<') else {
            break;
        };
        let start = index + relative;
        if source[start..].starts_with("<!--") {
            index = source[start + 4..]
                .find("-->")
                .map_or(bytes.len(), |end| start + 7 + end);
            continue;
        }
        let Some(end) = html_tag_end(source, start) else {
            break;
        };
        let tag = &source[start..end];
        let lower = tag.to_ascii_lowercase();
        let name = lower
            .trim_start_matches('<')
            .trim_start_matches('/')
            .split(|character: char| {
                character.is_ascii_whitespace() || character == '>' || character == '/'
            })
            .next()
            .unwrap_or_default();
        if !lower.starts_with("</")
            && matches!(
                name,
                "script"
                    | "style"
                    | "textarea"
                    | "title"
                    | "xmp"
                    | "iframe"
                    | "noembed"
                    | "noframes"
                    | "plaintext"
            )
        {
            scan_html_attributes(tag, start, &mut spans);
            let content_end = if name == "plaintext" {
                source.len()
            } else {
                find_raw_text_end(&source[end..], name).map_or(source.len(), |close| end + close)
            };
            if name == "style" {
                spans.extend(
                    css_reference_spans(&source[end..content_end])
                        .into_iter()
                        .map(|mut span| {
                            span.start += end;
                            span.end += end;
                            span
                        }),
                );
            }
            index = if content_end == source.len() {
                source.len()
            } else {
                source[content_end..]
                    .find('>')
                    .map_or(source.len(), |tail| content_end + tail + 1)
            };
            continue;
        }
        scan_html_attributes(tag, start, &mut spans);
        index = end;
    }
    spans
}

fn find_raw_text_end(source: &str, name: &str) -> Option<usize> {
    let marker = format!("</{name}");
    let source_bytes = source.as_bytes();
    let marker_bytes = marker.as_bytes();
    source_bytes
        .windows(marker_bytes.len())
        .enumerate()
        .find_map(|(index, window)| {
            if !window.eq_ignore_ascii_case(marker_bytes) {
                return None;
            }
            source_bytes
                .get(index + marker_bytes.len())
                .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(*byte, b'>' | b'/'))
                .then_some(index)
        })
}

fn html_tag_end(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut index = start + 1;
    let mut quote = None;
    while index < bytes.len() {
        match (quote, bytes[index]) {
            (Some(expected), byte) if byte == expected => quote = None,
            (None, byte @ (b'\'' | b'"')) => quote = Some(byte),
            (None, b'>') => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

fn scan_html_attributes(tag: &str, offset: usize, spans: &mut Vec<ReferenceSpan>) {
    let bytes = tag.as_bytes();
    let mut index = 1;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'-' | b':' | b'_'))
        {
            index += 1;
        }
        if name_start == index {
            index += 1;
            continue;
        }
        let name = &tag[name_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let quote = bytes
            .get(index)
            .copied()
            .filter(|byte| matches!(byte, b'\'' | b'"'));
        if quote.is_some() {
            index += 1;
        }
        let value_start = index;
        while index < bytes.len()
            && quote.map_or(
                !bytes[index].is_ascii_whitespace() && bytes[index] != b'>',
                |quote| bytes[index] != quote,
            )
        {
            index += 1;
        }
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "src" | "href" | "poster"
        ) {
            if let Some(destination) = decode_html_reference(&tag[value_start..index]) {
                spans.push(ReferenceSpan {
                    script_src: name.eq_ignore_ascii_case("src")
                        && starts_ascii_case(bytes, b"<script")
                        && bytes
                            .get(7)
                            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/'),
                    start: offset + value_start,
                    end: offset + index,
                    destination,
                });
            }
        } else if name.eq_ignore_ascii_case("srcset") {
            let value = &tag[value_start..index];
            let mut cursor = 0;
            for item in value.split(',') {
                let trimmed = item.trim_start();
                let source_destination =
                    trimmed.split_ascii_whitespace().next().unwrap_or_default();
                if let Some(relative) = value[cursor..].find(source_destination) {
                    let start = value_start + cursor + relative;
                    if let Some(destination) = decode_html_reference(source_destination) {
                        spans.push(ReferenceSpan {
                            script_src: false,
                            start: offset + start,
                            end: offset + start + source_destination.len(),
                            destination,
                        });
                    }
                }
                cursor += item.len() + 1;
            }
        } else if name.eq_ignore_ascii_case("style") {
            let value = &tag[value_start..index];
            if let Some((decoded, source_boundaries)) = decode_html_reference_with_map(value) {
                for mut span in css_reference_spans(&decoded) {
                    let Some(start) = source_boundaries.get(span.start).copied() else {
                        continue;
                    };
                    let Some(end) = source_boundaries.get(span.end).copied() else {
                        continue;
                    };
                    span.start = offset + value_start + start;
                    span.end = offset + value_start + end;
                    spans.push(span);
                }
            }
        }
        if quote.is_some() {
            index = index.saturating_add(1);
        }
    }
}

fn decode_html_reference(value: &str) -> Option<String> {
    decode_html_reference_with_map(value).map(|(decoded, _)| decoded)
}

fn decode_html_reference_with_map(value: &str) -> Option<(String, Vec<usize>)> {
    let mut decoded = String::with_capacity(value.len());
    let mut boundaries = vec![0];
    let mut index = 0;
    while index < value.len() {
        if value.as_bytes()[index] == b'&' {
            if let Some((replacement, source_end)) = decode_html_character_reference(value, index) {
                decoded.push_str(&replacement);
                boundaries.extend(std::iter::repeat_n(source_end, replacement.len()));
                index = source_end;
                continue;
            }
        }
        let character = value[index..].chars().next()?;
        decoded.push(character);
        let source_end = index + character.len_utf8();
        boundaries.extend(std::iter::repeat_n(source_end, character.len_utf8()));
        index = source_end;
    }
    Some((decoded, boundaries))
}

fn decode_html_character_reference(value: &str, start: usize) -> Option<(String, usize)> {
    let tail = &value[start + 1..];
    if let Some(numeric) = tail.strip_prefix('#') {
        let (radix, digits, prefix) = numeric
            .strip_prefix('x')
            .or_else(|| numeric.strip_prefix('X'))
            .map_or((10_u32, numeric, 0), |digits| (16_u32, digits, 1));
        let count = digits
            .bytes()
            .take_while(|byte| match radix {
                16 => byte.is_ascii_hexdigit(),
                _ => byte.is_ascii_digit(),
            })
            .count();
        if count == 0 {
            return None;
        }
        let mut number = 0_u32;
        let mut overflow = false;
        for byte in digits[..count].bytes() {
            let digit = (byte as char).to_digit(radix).unwrap_or(0);
            match number
                .checked_mul(radix)
                .and_then(|value| value.checked_add(digit))
            {
                Some(value) => number = value,
                None => overflow = true,
            }
        }
        let consumed = 1 + prefix + count;
        let semicolon = tail.as_bytes().get(consumed) == Some(&b';');
        let end = start + 1 + consumed + usize::from(semicolon);
        let character = if overflow {
            '\u{fffd}'
        } else {
            normalize_html_numeric_reference(number)
        };
        return Some((character.to_string(), end));
    }
    for &(name, replacement) in super::super::html_entities::HTML5_NAMED_REFERENCES {
        let Some(after) = tail.strip_prefix(name) else {
            continue;
        };
        if !name.ends_with(';')
            && after
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'=')
        {
            continue;
        }
        return Some((replacement.to_string(), start + 1 + name.len()));
    }
    None
}

fn normalize_html_numeric_reference(number: u32) -> char {
    let number = match number {
        0x80 => 0x20ac,
        0x82 => 0x201a,
        0x83 => 0x0192,
        0x84 => 0x201e,
        0x85 => 0x2026,
        0x86 => 0x2020,
        0x87 => 0x2021,
        0x88 => 0x02c6,
        0x89 => 0x2030,
        0x8a => 0x0160,
        0x8b => 0x2039,
        0x8c => 0x0152,
        0x8e => 0x017d,
        0x91 => 0x2018,
        0x92 => 0x2019,
        0x93 => 0x201c,
        0x94 => 0x201d,
        0x95 => 0x2022,
        0x96 => 0x2013,
        0x97 => 0x2014,
        0x98 => 0x02dc,
        0x99 => 0x2122,
        0x9a => 0x0161,
        0x9b => 0x203a,
        0x9c => 0x0153,
        0x9e => 0x017e,
        0x9f => 0x0178,
        other => other,
    };
    if number == 0 || number > 0x10ffff || (0xd800..=0xdfff).contains(&number) {
        '\u{fffd}'
    } else {
        char::from_u32(number).unwrap_or('\u{fffd}')
    }
}

fn resolved_path(base: &str, destination: &str) -> Option<String> {
    let destination = crate::file_web::assets::decode_local_reference(destination).ok()?;
    let mut components = Vec::new();
    for component in base.split('/').chain(destination.split('/')) {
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

fn to_http_response(
    response: crate::file_web::content::ContentResponse,
    profile: OriginProfile,
) -> HttpResponse {
    let policy = match profile {
        OriginProfile::ActiveContent => ResponsePolicy::CONTENT_WITH_PUBLIC_READ_CORS,
        OriginProfile::PdfOnly => ResponsePolicy::CONTENT,
    };
    let permit = response.memory_permit;
    let streaming_body = response.streaming_body;
    let mut converted = HttpResponse::new(
        response.status,
        response.content_type,
        response.body,
        policy,
    )
    .with_representation_length(response.content_length);
    if let Some(permit) = permit {
        converted = converted.with_memory_permit(permit);
    }
    if let Some(body) = streaming_body {
        converted = converted.with_streaming_body(response.content_length, body);
    }
    for (name, value) in response.headers {
        converted = converted.with_header(name, value);
    }
    converted
}

#[cfg(test)]
mod tokenizer_tests {
    use super::*;

    #[test]
    fn html_rewrite_changes_only_resource_attribute_tokens() {
        let html = r#"<!-- <img src='comment.png'> --><script>const s = "pic.png";</script><img src="pic.png" srcset="small.png 1x, big.png 2x"><video poster='poster.png'></video><p>pic.png</p>"#;
        let references = HashMap::from([
            ("pic.png".to_string(), "/opaque/pic".to_string()),
            ("small.png".to_string(), "/opaque/small".to_string()),
            ("big.png".to_string(), "/opaque/big".to_string()),
            ("poster.png".to_string(), "/opaque/poster".to_string()),
        ]);
        let rewritten = rewrite_spans(html, html_reference_spans(html), |destination| {
            references.get(destination).cloned()
        });
        assert!(rewritten.contains("const s = \"pic.png\""));
        assert!(rewritten.contains("<p>pic.png</p>"));
        assert!(rewritten.contains("<!-- <img src='comment.png'> -->"));
        assert!(rewritten.contains("src=\"/opaque/pic\""));
        assert!(rewritten.contains("srcset=\"/opaque/small 1x, /opaque/big 2x\""));
        assert!(rewritten.contains("poster='/opaque/poster'"));
    }

    #[test]
    fn four_live_documents_leave_bounded_replacement_headroom() {
        assert!(
            PROCESS_PREVIEW_LIMIT
                .saturating_mul(PREVIEW_RESERVATION_BYTES)
                .saturating_mul(2)
                <= PROCESS_PREVIEW_BYTES
        );
    }

    #[test]
    fn html_raw_text_inline_css_and_character_references_share_one_tokenizer() {
        let html = r#"<textarea><img src='inert.png'></textarea><title><img src='also-inert.png'></title><style>.x{background:url('style.png')}</style><p style="background:url(inline.png)"><img src="a&amp;b.png"></p>"#;
        let destinations = html_reference_destinations(html);
        assert!(!destinations.iter().any(|value| value == "inert.png"));
        assert!(!destinations.iter().any(|value| value == "also-inert.png"));
        assert!(destinations.iter().any(|value| value == "style.png"));
        assert!(
            destinations.iter().any(|value| value == "inline.png"),
            "{destinations:?}"
        );
        assert!(destinations.iter().any(|value| value == "a&b.png"));
    }

    #[test]
    fn html_attribute_references_preserve_literal_ampersands_and_normalize_numeric_entities() {
        let html = r#"<img src="pic.png?v=1&scale=2"><img src="a&b.png"><img src="caf&#xE9;.png"><p style="background:url(&quot;a&amp;b.png&quot;)"></p>"#;
        let destinations = html_reference_destinations(html);
        assert!(destinations
            .iter()
            .any(|value| value == "pic.png?v=1&scale=2"));
        assert!(destinations.iter().any(|value| value == "a&b.png"));
        assert!(destinations.iter().any(|value| value == "café.png"));
        assert!(
            destinations
                .iter()
                .filter(|value| *value == "a&b.png")
                .count()
                >= 2
        );
    }

    #[test]
    fn html5_named_legacy_and_overflow_references_match_attribute_decoding() {
        let html = r#"<img src="upper&AMP;case.png"><img src="caf&eacute;.png"><img src="a&not-a-browser-entity;b.png"><img src="x&amp=1.png"><img src="overflow&#999999999999999999999;.png"><p style="background:url(&NotEqualTilde;pic.png)"></p>"#;
        let destinations = html_reference_destinations(html);
        assert!(destinations.iter().any(|value| value == "upper&case.png"));
        assert!(destinations.iter().any(|value| value == "café.png"));
        assert!(destinations
            .iter()
            .any(|value| value == "a¬-a-browser-entity;b.png"));
        assert!(destinations.iter().any(|value| value == "x&amp=1.png"));
        assert!(destinations.iter().any(|value| value == "overflow�.png"));
        assert!(destinations.iter().any(|value| value == "≂̸pic.png"));
    }

    #[test]
    fn html_contexts_do_not_decode_raw_css_or_resume_inside_plaintext() {
        let html = r#"<style>.a{background:url('a&amp;b.png')}</style><p style="background:url(&quot;encoded.png&quot;)"></p><plaintext></plaintext><img src="inert.png"><scripture></script><img src="also-inert.png">"#;
        let destinations = html_reference_destinations(html);
        assert!(destinations.iter().any(|value| value == "a&amp;b.png"));
        assert!(!destinations.iter().any(|value| value == "a&b.png"));
        assert!(destinations.iter().any(|value| value == "encoded.png"));
        assert!(!destinations.iter().any(|value| value == "inert.png"));
        assert!(!destinations.iter().any(|value| value == "also-inert.png"));
    }

    #[test]
    fn encoded_literal_percent_is_canonicalized_exactly_once() {
        assert_eq!(
            resolved_path("styles", "literal%25.css").as_deref(),
            Some("styles/literal%.css")
        );
    }

    #[test]
    fn css_rewrite_skips_comments_and_strings_and_handles_import_and_url() {
        let css = r#"/* url(comment.png) */ .x::after{content:"url(text.png)"}@import "nested.css";.x{background:url('pic.png')}"#;
        let references = HashMap::from([
            ("nested.css".to_string(), "/opaque/nested".to_string()),
            ("pic.png".to_string(), "/opaque/pic".to_string()),
        ]);
        let rewritten = rewrite_spans(css, css_reference_spans(css), |destination| {
            references.get(destination).cloned()
        });
        assert!(rewritten.contains("/* url(comment.png) */"));
        assert!(rewritten.contains("content:\"url(text.png)\""));
        assert!(rewritten.contains("@import \"/opaque/nested\""));
        assert!(rewritten.contains("url('/opaque/pic')"));
    }
}
