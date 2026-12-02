//! Blocking fetching for the browser: HTTP(S) with manual redirects, a session cookie jar, `file:`
//! reads, and charset decoding of the body.
//!
//! Redirects are followed here rather than by ureq so that the method switch (303, and 301/302 on
//! POST) and the cookies of every hop are handled in one place.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use url::Url;

use crate::cookies::CookieJar;

/// Redirects followed before giving up.
pub const MAX_REDIRECTS: usize = 10;
/// Bodies are cut off after this many bytes; the response is marked `truncated`.
pub const MAX_BODY: usize = 10 * 1024 * 1024;
/// Whole-request timeout (connect, headers and body).
pub const TIMEOUT: Duration = Duration::from_secs(20);
/// `robotou/<version> (text browser)`.
pub const USER_AGENT: &str = concat!("robotou/", env!("CARGO_PKG_VERSION"), " (text browser)");
const ACCEPT: &str = "text/html, application/xhtml+xml;q=0.9, text/plain;q=0.8, */*;q=0.5";

/// How a request is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    Get,
    /// `application/x-www-form-urlencoded` body built from these name/value pairs.
    Post {
        form: Vec<(String, String)>,
    },
}

/// One navigation request. `referer` is sent as the `Referer` header when set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub url: Url,
    pub method: Method,
    pub referer: Option<Url>,
}

impl FetchRequest {
    pub fn get(url: Url) -> Self {
        Self {
            url,
            method: Method::Get,
            referer: None,
        }
    }
}

/// The final response after redirects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// URL of the last request (after redirects).
    pub final_url: Url,
    pub status: u16,
    /// The `Content-Type` header as sent; empty when absent. For `file:` it is guessed from the
    /// extension.
    pub content_type: String,
    pub body: Vec<u8>,
    /// Every redirect target, in order. Empty when there was no redirect.
    pub redirects: Vec<Url>,
    /// The body was longer than [`MAX_BODY`] and was cut off.
    pub truncated: bool,
}

struct RawResponse {
    status: u16,
    location: Option<String>,
    content_type: String,
    body: Vec<u8>,
    truncated: bool,
}

/// Fetches pages for one browsing session. Cookies live as long as the `Fetcher`.
pub struct Fetcher {
    agent: ureq::Agent,
    cookies: CookieJar,
    /// Pages go through Chromium when it is in use: see [`crate::chromium`].
    chromium: crate::chromium::Link,
}

impl Default for Fetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Fetcher {
    /// A fetcher with the default agent (proxy from the environment, 20 s timeout, no automatic
    /// redirects, non-2xx statuses returned as responses).
    pub fn new() -> Self {
        #[cfg(any(test, feature = "testing"))]
        if let Some(agent) = TEST_AGENT.get() {
            return Self::with_agent(agent.clone());
        }
        Self {
            chromium: crate::chromium::Link::default(),
            ..Self::with_agent(default_agent())
        }
    }

    /// A fetcher with a caller-built agent. Tests use this to bypass proxies for 127.0.0.1.
    pub fn with_agent(agent: ureq::Agent) -> Self {
        Self {
            agent,
            cookies: CookieJar::new(),
            chromium: crate::chromium::Link::text_only(),
        }
    }

    /// The engine settings and Chromium tab this fetcher uses, to share with its pane.
    pub fn chromium(&self) -> crate::chromium::Link {
        self.chromium.clone()
    }

    pub fn cookies(&self) -> &CookieJar {
        &self.cookies
    }

    /// Sends `req`, following up to [`MAX_REDIRECTS`] redirects. HTTP error statuses are returned
    /// as responses, not errors. `about:` URLs are an error: the pane renders them itself.
    ///
    /// With Chromium in use, an `http`/`https` page is loaded there, its scripts run, and the
    /// response is the HTML they leave. What is not a page (a PDF, an image, plain text), and a
    /// GET that Chromium cannot load, is fetched directly instead.
    pub fn fetch(&mut self, req: FetchRequest) -> Result<Response> {
        if matches!(req.url.scheme(), "http" | "https") {
            if let Some(page) = self.chromium.page().map_err(|e| anyhow::anyhow!(e))? {
                match page.load(&req) {
                    Ok(loaded) if loaded.mime.contains("html") => {
                        let redirects = if loaded.final_url == req.url {
                            Vec::new()
                        } else {
                            vec![loaded.final_url.clone()]
                        };
                        return Ok(Response {
                            final_url: loaded.final_url,
                            status: loaded.status,
                            content_type: format!("{}; charset=utf-8", loaded.mime),
                            body: loaded.html.into_bytes(),
                            redirects,
                            truncated: false,
                        });
                    }
                    Ok(_) => {}
                    // A form may have been sent: never send it twice.
                    Err(e) if matches!(req.method, Method::Post { .. }) => return Err(e),
                    Err(_) => {}
                }
            }
        }
        let FetchRequest {
            mut url,
            mut method,
            referer,
        } = req;
        let mut redirects = Vec::new();
        loop {
            let raw = match url.scheme() {
                "http" | "https" => self.send(&url, &method, referer.as_ref())?,
                "file" => read_file(&url)?,
                "about" => bail!("about: pages are rendered by the browser, not fetched"),
                other => bail!("unsupported URL scheme `{other}`"),
            };
            let is_redirect = matches!(raw.status, 301 | 302 | 303 | 307 | 308);
            if let (true, Some(location)) = (is_redirect, raw.location.as_deref()) {
                if redirects.len() >= MAX_REDIRECTS {
                    bail!("too many redirects (more than {MAX_REDIRECTS})");
                }
                let next = url
                    .join(location.trim())
                    .with_context(|| format!("bad redirect target `{location}`"))?;
                if !matches!(next.scheme(), "http" | "https") {
                    bail!("redirect to unsupported URL `{next}`");
                }
                let post = matches!(method, Method::Post { .. });
                if raw.status == 303 || (post && matches!(raw.status, 301 | 302)) {
                    method = Method::Get;
                }
                redirects.push(next.clone());
                url = next;
                continue;
            }
            return Ok(Response {
                final_url: url,
                status: raw.status,
                content_type: raw.content_type,
                body: raw.body,
                redirects,
                truncated: raw.truncated,
            });
        }
    }

    fn send(&mut self, url: &Url, method: &Method, referer: Option<&Url>) -> Result<RawResponse> {
        let mut headers: Vec<(&str, String)> = vec![("accept", ACCEPT.to_string())];
        if let Some(r) = referer {
            headers.push(("referer", r.to_string()));
        }
        if let Some(cookie) = self.cookies.header_for(url) {
            headers.push(("cookie", cookie));
        }
        let context = || format!("fetching {url}");
        let mut resp = match method {
            Method::Get => {
                let mut req = self.agent.get(url.as_str());
                for (k, v) in &headers {
                    req = req.header(*k, v.as_str());
                }
                req.call().with_context(context)?
            }
            Method::Post { form } => {
                let mut req = self.agent.post(url.as_str());
                for (k, v) in &headers {
                    req = req.header(*k, v.as_str());
                }
                req.send_form(form.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                    .with_context(context)?
            }
        };
        let status = resp.status().as_u16();
        for value in resp.headers().get_all("set-cookie") {
            if let Ok(value) = value.to_str() {
                self.cookies.store(url, value);
            }
        }
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut body = Vec::new();
        let reader = resp.body_mut().with_config().reader();
        (reader)
            .take(MAX_BODY as u64 + 1)
            .read_to_end(&mut body)
            .with_context(context)?;
        let truncated = body.len() > MAX_BODY;
        body.truncate(MAX_BODY);
        Ok(RawResponse {
            status,
            location,
            content_type,
            body,
            truncated,
        })
    }
}

/// Set by [`crate::testing::install_test_agent`]: tests reach their local server through it.
#[cfg(any(test, feature = "testing"))]
pub(crate) static TEST_AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();

fn default_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_global(Some(TIMEOUT))
            .user_agent(USER_AGENT)
            .build(),
    )
}

fn read_file(url: &Url) -> Result<RawResponse> {
    let path = url
        .to_file_path()
        .map_err(|()| anyhow!("not a local file path: {url}"))?;
    if path.is_dir() {
        bail!("{} is a directory", path.display());
    }
    let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    let mut body = Vec::new();
    file.take(MAX_BODY as u64 + 1)
        .read_to_end(&mut body)
        .with_context(|| format!("reading {}", path.display()))?;
    let truncated = body.len() > MAX_BODY;
    body.truncate(MAX_BODY);
    Ok(RawResponse {
        status: 200,
        location: None,
        content_type: guess_content_type(&path).to_string(),
        body,
        truncated,
    })
}

fn guess_content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" | "xhtml" => "text/html",
        "txt" | "md" | "rs" | "toml" | "json" | "log" | "csv" => "text/plain",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        _ => "application/octet-stream",
    }
}

/// Turns the body bytes into text.
///
/// Order: a byte order mark (UTF-8, UTF-16LE, UTF-16BE) wins; then the `charset` parameter of
/// `content_type`; then, when `sniff` is set, a `<meta charset>` or `<meta http-equiv>` declaration
/// in the first 2 KB. Without any of these the body is read as UTF-8, invalid sequences replaced.
/// Supported charsets are UTF-8, ISO-8859-1 (also as `latin1` / `us-ascii`) and windows-1252; any
/// other label falls back to lossy UTF-8.
pub fn decode(body: &[u8], content_type: &str, sniff: bool) -> String {
    if let Some(rest) = body.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = body.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, true);
    }
    if let Some(rest) = body.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false);
    }
    let label = charset_param(content_type).or_else(|| {
        if sniff {
            meta_charset(&body[..body.len().min(2048)])
        } else {
            None
        }
    });
    match label.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" | "l1" | "us-ascii" | "ascii")
        | Some("windows-1252" | "cp1252" | "x-cp1252") => decode_windows_1252(body),
        _ => String::from_utf8_lossy(body).into_owned(),
    }
}

fn decode_utf16(bytes: &[u8], little: bool) -> String {
    let (pairs, _odd) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs
        .iter()
        .map(|&pair| {
            if little {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

/// windows-1252 (which is what the WHATWG spec uses for ISO-8859-1 labels too).
fn decode_windows_1252(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => {
                char::from_u32(WINDOWS_1252_HIGH[usize::from(b - 0x80)]).unwrap_or('\u{FFFD}')
            }
            _ => char::from(b),
        })
        .collect()
}

/// Code points for bytes 0x80–0x9F. 0x81, 0x8D, 0x8F, 0x90 and 0x9D map to the C1 controls.
const WINDOWS_1252_HIGH: [u32; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

/// The `charset=` parameter of a Content-Type value.
fn charset_param(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|part| {
        let part = part.trim();
        let (key, value) = part.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'').trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// A `charset` declared in a `<meta>` tag of `head`.
fn meta_charset(head: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = text[from..].find("<meta") {
        let start = from + found;
        let end = text[start..].find('>').map_or(text.len(), |e| start + e);
        let tag = &text[start..end];
        if let Some(pos) = tag.find("charset") {
            let rest = tag[pos + "charset".len()..].trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim_start().trim_start_matches(['"', '\'']);
                let label: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
                    .collect();
                if !label.is_empty() {
                    return Some(label);
                }
            }
        }
        from = end.min(text.len());
        if from >= text.len() {
            break;
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::{serve, test_agent, Reply, Req};

    fn fetcher() -> Fetcher {
        Fetcher::with_agent(test_agent())
    }

    fn get(url: &str) -> FetchRequest {
        FetchRequest::get(Url::parse(url).expect("url"))
    }

    fn text(resp: &Response) -> String {
        String::from_utf8_lossy(&resp.body).into_owned()
    }

    /// Echoes method, target and body so that tests can see what was sent.
    fn echo(req: &Req) -> Reply {
        Reply::text(
            200,
            &format!(
                "{} {} {}",
                req.method,
                req.target,
                String::from_utf8_lossy(&req.body)
            ),
        )
    }

    #[test]
    fn redirect_chain_and_method_switch() {
        let base = serve(|req| match req.target.as_str() {
            "/a" => Reply::redirect(301, "/b"),
            "/b" => Reply::redirect(307, "/c"),
            "/c" => Reply::redirect(308, "/end"),
            _ => echo(req),
        });
        let mut f = fetcher();
        let resp = f.fetch(get(&format!("{base}/a"))).expect("fetch");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.final_url.path(), "/end");
        assert_eq!(resp.redirects.len(), 3);
        assert_eq!(resp.redirects[0].path(), "/b");
        assert_eq!(text(&resp), "GET /end ");
    }

    #[test]
    fn post_keeps_method_on_307_and_switches_on_302_and_303() {
        let base = serve(|req| match req.target.as_str() {
            "/keep" => Reply::redirect(307, "/echo"),
            "/to-get" => Reply::redirect(302, "/echo"),
            "/see-other" => Reply::redirect(303, "/echo"),
            _ => echo(req),
        });
        let post = |path: &str| FetchRequest {
            url: Url::parse(&format!("{base}{path}")).expect("url"),
            method: Method::Post {
                form: vec![("q".into(), "a b&c".into())],
            },
            referer: None,
        };
        let mut f = fetcher();
        let kept = f.fetch(post("/keep")).expect("307");
        assert_eq!(text(&kept), "POST /echo q=a+b%26c");
        let to_get = f.fetch(post("/to-get")).expect("302");
        assert_eq!(text(&to_get), "GET /echo ");
        let see_other = f.fetch(post("/see-other")).expect("303");
        assert_eq!(text(&see_other), "GET /echo ");
    }

    #[test]
    fn redirect_loop_is_an_error() {
        let base = serve(|_| Reply::redirect(302, "/loop"));
        let mut f = fetcher();
        let err = f.fetch(get(&format!("{base}/loop"))).expect_err("loop");
        assert!(err.to_string().contains("too many redirects"), "{err}");
    }

    #[test]
    fn cookies_are_stored_sent_and_deleted() {
        let base = serve(|req| match req.target.as_str() {
            "/login" => Reply::text(200, "in").with_header("set-cookie", "sid=abc; Path=/"),
            "/logout" => {
                Reply::text(200, "out").with_header("set-cookie", "sid=; Path=/; Max-Age=0")
            }
            "/echo" => Reply::text(200, req.header("cookie").unwrap_or("none")),
            _ => Reply::text(404, "nope"),
        });
        let mut f = fetcher();
        f.fetch(get(&format!("{base}/login"))).expect("login");
        assert_eq!(f.cookies().len(), 1);
        assert_eq!(
            text(&f.fetch(get(&format!("{base}/echo"))).expect("echo")),
            "sid=abc"
        );
        f.fetch(get(&format!("{base}/logout"))).expect("logout");
        assert_eq!(
            text(&f.fetch(get(&format!("{base}/echo"))).expect("echo")),
            "none"
        );
    }

    #[test]
    fn error_status_is_a_response() {
        let base = serve(|_| Reply::text(404, "missing page"));
        let resp = fetcher()
            .fetch(get(&format!("{base}/nothing")))
            .expect("404 is not an error");
        assert_eq!(resp.status, 404);
        assert_eq!(text(&resp), "missing page");
        assert!(resp.redirects.is_empty());
    }

    #[test]
    fn referer_and_accept_are_sent() {
        let base = serve(|req| {
            Reply::text(
                200,
                &format!(
                    "{} | {}",
                    req.header("referer").unwrap_or("-"),
                    req.header("accept").unwrap_or("-")
                ),
            )
        });
        let mut req = get(&format!("{base}/page"));
        req.referer = Some(Url::parse("http://origin.test/start").expect("url"));
        let resp = fetcher().fetch(req).expect("fetch");
        let body = text(&resp);
        assert!(
            body.starts_with("http://origin.test/start | text/html"),
            "{body}"
        );
    }

    #[test]
    fn latin1_body_is_decoded_with_header_charset() {
        let base = serve(|_| {
            Reply::bytes(200, b"<p>caf\xE9 \x93q\x94</p>".to_vec())
                .with_header("content-type", "text/html; charset=ISO-8859-1")
        });
        let resp = fetcher()
            .fetch(get(&format!("{base}/latin")))
            .expect("fetch");
        assert_eq!(resp.content_type, "text/html; charset=ISO-8859-1");
        assert_eq!(
            decode(&resp.body, &resp.content_type, true),
            "<p>café \u{201C}q\u{201D}</p>"
        );
    }

    #[test]
    fn oversized_body_is_truncated_at_ten_megabytes() {
        let base = serve(|_| Reply::filled(200, MAX_BODY + 1024 * 1024, b'x'));
        let resp = fetcher().fetch(get(&format!("{base}/big"))).expect("fetch");
        assert!(resp.truncated);
        assert_eq!(resp.body.len(), MAX_BODY);
        assert!(resp.body.iter().all(|&b| b == b'x'));
    }

    #[test]
    fn file_urls_are_read_from_disk() {
        let dir = std::env::temp_dir().join(format!("robotou-browser-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("page.html");
        std::fs::write(&path, "<h1>local</h1>").expect("write");
        let url = Url::from_file_path(&path).expect("file url");
        let resp = fetcher()
            .fetch(FetchRequest::get(url.clone()))
            .expect("file fetch");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type, "text/html");
        assert_eq!(text(&resp), "<h1>local</h1>");
        assert_eq!(resp.final_url, url);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn about_and_unknown_schemes_are_errors() {
        let mut f = fetcher();
        let about = f.fetch(get("about:home")).expect_err("about");
        assert!(about.to_string().contains("about:"), "{about}");
        assert!(f.fetch(get("ftp://example.test/x")).is_err());
    }

    #[test]
    fn decode_charsets_and_boms() {
        assert_eq!(decode("héllo".as_bytes(), "text/html", true), "héllo");
        assert_eq!(
            decode(b"\xE9t\xE9", "text/html; charset=latin1", false),
            "été"
        );
        assert_eq!(
            decode(b"\x80 \x99", "text/plain; charset=\"windows-1252\"", false),
            "€ ™"
        );
        let meta = b"<html><head><META HTTP-EQUIV=\"Content-Type\" content=\"text/html; charset=iso-8859-1\"></head><body>\xE9</body></html>";
        assert_eq!(decode(meta, "text/html", true), "<html><head><META HTTP-EQUIV=\"Content-Type\" content=\"text/html; charset=iso-8859-1\"></head><body>é</body></html>");
        assert!(
            decode(b"<meta charset=\"latin1\">\xE9", "text/html", false).ends_with('\u{FFFD}'),
            "meta ignored when not sniffing"
        );
        assert_eq!(
            decode(b"<meta charset=\"latin1\">\xE9", "text/html", true),
            "<meta charset=\"latin1\">é"
        );
        assert_eq!(decode(b"\xEF\xBB\xBFabc", "text/html", true), "abc");
        let utf16: Vec<u8> = [0xFFu8, 0xFE]
            .into_iter()
            .chain("hi é".encode_utf16().flat_map(|u| u.to_le_bytes()))
            .collect();
        assert_eq!(decode(&utf16, "text/html", true), "hi é");
        let utf16be: Vec<u8> = [0xFEu8, 0xFF]
            .into_iter()
            .chain("ok".encode_utf16().flat_map(|u| u.to_be_bytes()))
            .collect();
        assert_eq!(decode(&utf16be, "", false), "ok");
        assert_eq!(
            decode(b"a\xFFb", "text/html; charset=shift_jis", false),
            "a\u{FFFD}b"
        );
        // The header wins over a conflicting meta tag.
        assert_eq!(
            decode(
                b"<meta charset=utf-8>\xE9",
                "text/html; charset=windows-1252",
                true
            ),
            "<meta charset=utf-8>é"
        );
    }
}
