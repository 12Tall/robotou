//! Read-only responders for isolated active content and native PDF/media ranges.
//!
//! These responders intentionally know no FileWeb control token, mutation route, workspace path, or
//! SSH host. A PDF-only instance cannot serve HTML even if handed an HTML asset ID.

use std::collections::BTreeMap;
use std::io::Write;
use std::ops::RangeInclusive;
use std::sync::Arc;

use super::assets::{AssetError, AssetId, AssetKind, AssetMap, DocumentAssetId, Snapshot};

pub const HTML_IFRAME_SANDBOX: &str = "allow-scripts";
pub const CONTENT_PERMISSIONS_POLICY: &str = "accelerometer=(), autoplay=(), camera=(), clipboard-read=(), clipboard-write=(), display-capture=(), encrypted-media=(), fullscreen=(), geolocation=(), gyroscope=(), magnetometer=(), microphone=(), midi=(), payment=(), picture-in-picture=(), publickey-credentials-get=(), screen-wake-lock=(), serial=(), usb=()";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginProfile {
    /// Script-enabled HTML/Markdown/media origin, always sandboxed by both HTTP and iframe policy.
    ActiveContent,
    /// Native-viewer fallback selected by the browser probe. It serves only application/pdf.
    PdfOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentRequest {
    pub method: String,
    pub host: String,
    pub path: String,
    pub range: Option<String>,
}

#[derive(Clone)]
pub struct ContentResponse {
    pub status: u16,
    pub content_type: &'static str,
    /// Length of the selected representation. For HEAD this remains nonzero while `body` is empty.
    pub content_length: usize,
    pub body: Vec<u8>,
    pub headers: BTreeMap<&'static str, String>,
    pub memory_permit: Option<Arc<crate::web_local::ResponseMemoryPermit>>,
    pub streaming_body: Option<Arc<dyn crate::web_local::StreamingBody>>,
}

struct SnapshotBody {
    snapshot: Snapshot,
    start: usize,
    end: usize,
}

impl crate::web_local::StreamingBody for SnapshotBody {
    fn write_to(&self, output: &mut dyn Write) -> std::io::Result<()> {
        self.snapshot
            .write_range(self.start, self.end, output)
            .map_err(std::io::Error::other)
    }
}

impl ContentResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.as_str()))
    }

    /// Writes the finite response without adding cookies, X-Frame-Options, or control-plane CORS.
    pub fn write_to(&self, output: &mut impl Write) -> std::io::Result<()> {
        write!(
            output,
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
            self.status,
            status_reason(self.status),
            self.content_type,
            self.content_length
        )?;
        for (name, value) in &self.headers {
            write!(output, "{name}: {value}\r\n")?;
        }
        output.write_all(b"Connection: close\r\n\r\n")?;
        if let Some(body) = &self.streaming_body {
            body.write_to(output)?;
        } else {
            output.write_all(&self.body)?;
        }
        output.flush()
    }
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

pub struct ContentResponder {
    assets: Arc<AssetMap>,
    expected_host: String,
    control_origin: String,
    profile: OriginProfile,
}

impl ContentResponder {
    pub fn new(
        assets: Arc<AssetMap>,
        expected_host: impl Into<String>,
        control_origin: impl Into<String>,
        profile: OriginProfile,
    ) -> Self {
        Self {
            assets,
            expected_host: expected_host.into(),
            control_origin: control_origin.into(),
            profile,
        }
    }

    pub fn handle(&self, request: &ContentRequest) -> ContentResponse {
        let mut response = self.handle_inner(request);
        if request.method == "HEAD" {
            response.body.clear();
            response.streaming_body = None;
        }
        response
    }

    fn handle_inner(&self, request: &ContentRequest) -> ContentResponse {
        if request.host != self.expected_host {
            return self.error(403, "wrong loopback authority");
        }
        if !matches!(request.method.as_str(), "GET" | "HEAD") {
            return self.error(405, "content capabilities are GET/HEAD only");
        }
        let Some((document, asset)) = parse_asset_path(&request.path) else {
            return self.error(404, "asset not found");
        };
        let snapshot = match self.assets.get(&document, &asset) {
            Ok(snapshot) => snapshot,
            Err(AssetError::Revoked | AssetError::UnknownDocument | AssetError::UnknownAsset) => {
                return self.error(404, "asset not found")
            }
            Err(error) => return self.error(500, &error.to_string()),
        };
        if self.profile == OriginProfile::PdfOnly && snapshot.kind() != AssetKind::Pdf {
            return self.error(404, "PDF origin serves PDF only");
        }
        if self.profile == OriginProfile::ActiveContent && snapshot.kind() == AssetKind::Pdf {
            return self.error(404, "PDF requires the PDF-only origin");
        }
        self.serve_snapshot(request, snapshot)
    }

    fn serve_snapshot(&self, request: &ContentRequest, snapshot: Snapshot) -> ContentResponse {
        let full_length = snapshot.len();
        let range_capable = matches!(
            snapshot.kind(),
            AssetKind::Pdf | AssetKind::Audio | AssetKind::Video
        );
        let selected = if let Some(header) = request.range.as_deref() {
            if !range_capable {
                return self.range_error(full_length);
            }
            match parse_single_range(header, full_length) {
                Ok(range) => Some(range),
                Err(RangeError) => return self.range_error(full_length),
            }
        } else {
            None
        };
        let (status, start, end) = match selected {
            Some(range) => (206, *range.start(), *range.end()),
            None if full_length == 0 => (200, 0, 0),
            None => (200, 0, full_length - 1),
        };
        let length = if full_length == 0 { 0 } else { end - start + 1 };
        const STREAM_THRESHOLD: usize = 1024 * 1024;
        const STREAM_RESERVATION: usize = 64 * 1024;
        let streaming = request.method != "HEAD" && length > STREAM_THRESHOLD;
        let reserved_bytes = if streaming {
            STREAM_RESERVATION
        } else {
            length
        };
        let memory_permit = if request.method == "HEAD" || length == 0 {
            None
        } else {
            match crate::web_local::try_reserve_response_memory(reserved_bytes) {
                Some(permit) => Some(permit),
                None => return self.error(503, "the global preview response budget is busy"),
            }
        };
        let streaming_body = streaming.then(|| {
            Arc::new(SnapshotBody {
                snapshot: snapshot.clone(),
                start,
                end: end + 1,
            }) as Arc<dyn crate::web_local::StreamingBody>
        });
        let body = if request.method == "HEAD" || full_length == 0 || streaming {
            Vec::new()
        } else {
            match snapshot.read_range(start, end + 1) {
                Ok(bytes) => bytes,
                Err(error) => return self.error(500, &error.to_string()),
            }
        };
        let mut headers = self.security_headers(snapshot.kind());
        if range_capable {
            headers.insert("Accept-Ranges", "bytes".into());
        }
        if status == 206 {
            headers.insert(
                "Content-Range",
                format!("bytes {start}-{end}/{full_length}"),
            );
        }
        if snapshot.kind() == AssetKind::Pdf {
            headers.insert("Content-Disposition", "inline".into());
        }
        ContentResponse {
            status,
            content_type: snapshot.mime(),
            content_length: length,
            body,
            headers,
            memory_permit,
            streaming_body,
        }
    }

    fn security_headers(&self, kind: AssetKind) -> BTreeMap<&'static str, String> {
        let mut headers = common_headers();
        match self.profile {
            OriginProfile::ActiveContent => {
                headers.insert("Access-Control-Allow-Origin", "*".into());
                headers.insert(
                    "Content-Security-Policy",
                    active_content_csp(&self.control_origin, kind),
                );
            }
            OriginProfile::PdfOnly => {
                headers.insert(
                    "Content-Security-Policy",
                    format!(
                        "default-src 'none'; frame-ancestors {}",
                        self.control_origin
                    ),
                );
            }
        }
        headers
    }

    fn error(&self, status: u16, message: &str) -> ContentResponse {
        let body = message.as_bytes().to_vec();
        ContentResponse {
            status,
            content_type: "text/plain; charset=utf-8",
            content_length: body.len(),
            body,
            headers: common_headers(),
            memory_permit: None,
            streaming_body: None,
        }
    }

    fn range_error(&self, full_length: usize) -> ContentResponse {
        let mut response = self.error(416, "requested range is not satisfiable");
        response
            .headers
            .insert("Content-Range", format!("bytes */{full_length}"));
        response.headers.insert("Accept-Ranges", "bytes".into());
        response
    }
}

fn common_headers() -> BTreeMap<&'static str, String> {
    BTreeMap::from([
        ("Cache-Control", "no-store".into()),
        ("X-Content-Type-Options", "nosniff".into()),
        ("Referrer-Policy", "no-referrer".into()),
        ("X-DNS-Prefetch-Control", "off".into()),
        ("Permissions-Policy", CONTENT_PERMISSIONS_POLICY.into()),
    ])
}

fn active_content_csp(control_origin: &str, kind: AssetKind) -> String {
    let execution = if matches!(kind, AssetKind::Html | AssetKind::Markdown) {
        "script-src 'self' 'unsafe-inline' http: https:; style-src 'self' 'unsafe-inline' http: https:; img-src 'self' data: blob: http: https:; media-src 'self' blob: http: https:; font-src 'self' data: http: https:; connect-src 'self' http: https:;"
    } else {
        "script-src 'none'; style-src 'none'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self' data:; connect-src 'none';"
    };
    format!(
        "default-src 'none'; {execution} worker-src 'none'; child-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors {control_origin}; navigate-to 'none'; sandbox allow-scripts"
    )
}

fn parse_asset_path(path: &str) -> Option<(DocumentAssetId, AssetId)> {
    if path.contains(['?', '#']) {
        return None;
    }
    let mut parts = path.split('/');
    if !parts.next()?.is_empty() || parts.next()? != "content" {
        return None;
    }
    let document = parts.next()?;
    let asset = parts.next()?;
    if document.is_empty() || asset.is_empty() || parts.next().is_some() {
        return None;
    }
    if !document
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        || !asset
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some((
        DocumentAssetId::from_opaque(document.to_owned()),
        AssetId::from_opaque(asset.to_owned()),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeError;

/// RFC 7233 single byte range subset. Multiple, empty, malformed, and unsatisfiable ranges fail.
pub fn parse_single_range(value: &str, length: usize) -> Result<RangeInclusive<usize>, RangeError> {
    let value = value.strip_prefix("bytes=").ok_or(RangeError)?;
    if value.is_empty() || value.contains(',') || length == 0 {
        return Err(RangeError);
    }
    let (start, end) = value.split_once('-').ok_or(RangeError)?;
    if start.is_empty() {
        let suffix = end.parse::<usize>().map_err(|_| RangeError)?;
        if suffix == 0 {
            return Err(RangeError);
        }
        let count = suffix.min(length);
        return Ok(length - count..=length - 1);
    }
    let start = start.parse::<usize>().map_err(|_| RangeError)?;
    if start >= length {
        return Err(RangeError);
    }
    let end = if end.is_empty() {
        length - 1
    } else {
        end.parse::<usize>()
            .map_err(|_| RangeError)?
            .min(length - 1)
    };
    if end < start {
        return Err(RangeError);
    }
    Ok(start..=end)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};

    use super::*;
    use crate::file_web::assets::{AssetBudgets, FrozenAssetSource};

    struct CountingSource {
        reads: AtomicUsize,
        bytes: Vec<u8>,
    }

    impl FrozenAssetSource for CountingSource {
        fn read_frozen(&self, _path: &ScopedPath, limit: usize) -> Result<Vec<u8>, AssetError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.bytes.len() > limit {
                return Err(AssetError::AssetTooLarge { maximum: limit });
            }
            Ok(self.bytes.clone())
        }
    }

    fn fixture(
        name: &str,
        bytes: &[u8],
        profile: OriginProfile,
    ) -> (
        Arc<AssetMap>,
        ContentResponder,
        ContentRequest,
        Arc<CountingSource>,
    ) {
        let source = Arc::new(CountingSource {
            reads: AtomicUsize::new(0),
            bytes: bytes.to_vec(),
        });
        let assets = Arc::new(AssetMap::default());
        let document = assets.create_document(
            source.clone(),
            EndpointPlatform::Unix,
            ScopedPath::root(),
            AssetBudgets {
                maximum_assets: 4,
                maximum_total_bytes: 1024,
                maximum_asset_bytes: 1024,
            },
        );
        let asset = assets.add_relative(&document, name).unwrap();
        let responder = ContentResponder::new(
            assets.clone(),
            "127.0.0.1:41000",
            "http://127.0.0.1:42000",
            profile,
        );
        let request = ContentRequest {
            method: "GET".into(),
            host: "127.0.0.1:41000".into(),
            path: AssetMap::asset_url(&document, &asset),
            range: None,
        };
        (assets, responder, request, source)
    }

    #[test]
    fn large_content_streams_from_the_frozen_snapshot_without_a_full_response_copy() {
        let assets = Arc::new(AssetMap::default());
        let source = Arc::new(CountingSource {
            reads: AtomicUsize::new(0),
            bytes: Vec::new(),
        });
        let document = assets.create_document(
            source,
            EndpointPlatform::Unix,
            ScopedPath::root(),
            AssetBudgets {
                maximum_assets: 1,
                maximum_total_bytes: 2 * 1024 * 1024,
                maximum_asset_bytes: 2 * 1024 * 1024,
            },
        );
        let bytes = vec![b'x'; 2 * 1024 * 1024];
        let asset = assets
            .add_bytes(&document, "large.mp4", bytes.clone())
            .unwrap();
        let responder = ContentResponder::new(
            assets,
            "127.0.0.1:41000",
            "http://127.0.0.1:42000",
            OriginProfile::ActiveContent,
        );
        let response = responder.handle(&ContentRequest {
            method: "GET".into(),
            host: "127.0.0.1:41000".into(),
            path: AssetMap::asset_url(&document, &asset),
            range: None,
        });
        assert!(response.body.is_empty());
        assert!(response.streaming_body.is_some());
        let mut wire = Vec::new();
        response.write_to(&mut wire).unwrap();
        assert!(wire.ends_with(&bytes));
    }

    #[test]
    fn full_partial_suffix_head_empty_and_invalid_ranges_are_exact() {
        let (_assets, responder, mut request, source) =
            fixture("movie.mp4", b"0123456789", OriginProfile::ActiveContent);
        let full = responder.handle(&request);
        assert_eq!(
            (full.status, full.content_length, full.body),
            (200, 10, b"0123456789".to_vec())
        );
        request.range = Some("bytes=2-5".into());
        let partial = responder.handle(&request);
        assert_eq!(
            (
                partial.status,
                partial.content_length,
                partial.body.as_slice()
            ),
            (206, 4, b"2345".as_slice())
        );
        assert_eq!(partial.header("Content-Range"), Some("bytes 2-5/10"));
        request.range = Some("bytes=-3".into());
        assert_eq!(responder.handle(&request).body, b"789");
        request.method = "HEAD".into();
        let head = responder.handle(&request);
        assert_eq!(
            (head.status, head.content_length, head.body.len()),
            (206, 3, 0)
        );
        request.method = "GET".into();
        for invalid in [
            "bytes=",
            "bytes=4-2",
            "bytes=99-",
            "bytes=0-1,3-4",
            "items=0-1",
        ] {
            request.range = Some(invalid.into());
            let response = responder.handle(&request);
            assert_eq!(response.status, 416, "{invalid}");
            assert_eq!(response.header("Content-Range"), Some("bytes */10"));
        }
        assert_eq!(
            source.reads.load(Ordering::SeqCst),
            1,
            "seeking must use the frozen snapshot, not fetch again"
        );

        let (_assets, empty, request, _) = fixture("empty.mp4", b"", OriginProfile::ActiveContent);
        let response = empty.handle(&request);
        assert_eq!(
            (
                response.status,
                response.content_length,
                response.body.len()
            ),
            (200, 0, 0)
        );
    }

    #[test]
    fn active_content_is_read_only_sandboxed_and_has_bounded_cors() {
        let (_assets, responder, mut request, _) = fixture(
            "index.html",
            b"<script>1</script>",
            OriginProfile::ActiveContent,
        );
        let response = responder.handle(&request);
        assert_eq!(response.status, 200);
        assert_eq!(response.header("Access-Control-Allow-Origin"), Some("*"));
        let csp = response.header("Content-Security-Policy").unwrap();
        for required in [
            "sandbox allow-scripts",
            "worker-src 'none'",
            "form-action 'none'",
            "frame-src 'none'",
            "navigate-to 'none'",
        ] {
            assert!(csp.contains(required), "missing {required}");
        }
        assert!(
            csp.contains("http: https:"),
            "internet resources remain allowed"
        );
        assert!(response.header("Cache-Control").is_some());
        assert!(response.header("X-Content-Type-Options").is_some());
        assert!(response.header("Referrer-Policy").is_some());
        assert!(response.header("Permissions-Policy").is_some());
        assert!(response.header("X-Frame-Options").is_none());
        let mut wire = Vec::new();
        response.write_to(&mut wire).unwrap();
        let wire = String::from_utf8(wire).unwrap();
        assert!(wire.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(wire.contains("Content-Length: 18\r\n"));
        assert!(!wire.to_ascii_lowercase().contains("x-frame-options"));
        request.method = "POST".into();
        assert_eq!(responder.handle(&request).status, 405);
        request.method = "OPTIONS".into();
        assert_eq!(responder.handle(&request).status, 405);
        request.method = "GET".into();
        request.path = "/api/save".into();
        assert_eq!(responder.handle(&request).status, 404);
    }

    #[test]
    fn pdf_probe_profile_serves_only_exact_pdf_with_native_viewer_headers() {
        let (_assets, pdf, mut request, _) =
            fixture("document.pdf", b"%PDF-1.7\n", OriginProfile::PdfOnly);
        let response = pdf.handle(&request);
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "application/pdf");
        assert_eq!(response.header("Content-Disposition"), Some("inline"));
        assert_eq!(response.header("Accept-Ranges"), Some("bytes"));
        assert!(response
            .header("Content-Security-Policy")
            .unwrap()
            .contains("frame-ancestors http://127.0.0.1:42000"));
        assert!(response.header("Access-Control-Allow-Origin").is_none());
        request.method = "HEAD".into();
        let head = pdf.handle(&request);
        assert_eq!(
            (head.status, head.content_length, head.body.len()),
            (200, 9, 0)
        );

        let (_assets, pdf_origin, html_request, _) =
            fixture("index.html", b"<h1>x</h1>", OriginProfile::PdfOnly);
        assert_eq!(pdf_origin.handle(&html_request).status, 404);
    }

    #[test]
    fn wrong_host_unknown_capability_and_revocation_fail_closed() {
        let (assets, responder, mut request, _) =
            fixture("pic.png", b"png", OriginProfile::ActiveContent);
        request.host = "127.0.0.1:9".into();
        assert_eq!(responder.handle(&request).status, 403);
        request.host = "127.0.0.1:41000".into();
        let document_id = request.path.split('/').nth(2).unwrap().to_owned();
        request.path = format!("/content/{document_id}/unknown");
        assert_eq!(responder.handle(&request).status, 404);
        let document = DocumentAssetId::from_opaque(document_id);
        assert!(assets.revoke(&document));
        assert_eq!(responder.handle(&request).status, 404);
    }
}
