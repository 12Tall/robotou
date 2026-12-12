use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Injectable bounds for a loopback HTTP listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionLimits {
    pub max_header_bytes: usize,
    pub max_body_bytes: usize,
    pub max_connections: usize,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            max_header_bytes: 64 * 1024,
            max_body_bytes: 16 * 1024 * 1024,
            max_connections: 32,
            read_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(15),
        }
    }
}

/// A bounded HTTP/1.x request. Header names are normalized to lowercase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub version: String,
    headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramePolicy {
    Deny,
    SameOrigin,
    /// Framing is controlled by the caller's CSP. No conflicting X-Frame-Options is emitted.
    Content,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorsPolicy {
    /// Default for trusted APIs and shells.
    None,
    /// Explicitly opt a read-only content response into opaque-origin reads.
    AnyOrigin,
}

/// Security headers applied independently of route dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponsePolicy {
    pub frame: FramePolicy,
    pub cors: CorsPolicy,
}

impl ResponsePolicy {
    pub const TRUSTED: Self = Self {
        frame: FramePolicy::Deny,
        cors: CorsPolicy::None,
    };

    pub const CONTENT: Self = Self {
        frame: FramePolicy::Content,
        cors: CorsPolicy::None,
    };

    pub const CONTENT_WITH_PUBLIC_READ_CORS: Self = Self {
        frame: FramePolicy::Content,
        cors: CorsPolicy::AnyOrigin,
    };
}

const GLOBAL_RESPONSE_BYTE_LIMIT: usize = 512 * 1024 * 1024;
static ACTIVE_RESPONSE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, PartialEq, Eq)]
pub struct ResponseMemoryPermit {
    bytes: usize,
}

impl Drop for ResponseMemoryPermit {
    fn drop(&mut self) {
        ACTIVE_RESPONSE_BYTES.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

pub fn try_reserve_response_memory(bytes: usize) -> Option<Arc<ResponseMemoryPermit>> {
    loop {
        let active = ACTIVE_RESPONSE_BYTES.load(Ordering::Acquire);
        if active.saturating_add(bytes) > GLOBAL_RESPONSE_BYTE_LIMIT {
            return None;
        }
        if ACTIVE_RESPONSE_BYTES
            .compare_exchange_weak(active, active + bytes, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(Arc::new(ResponseMemoryPermit { bytes }));
        }
    }
}

pub trait StreamingBody: Send + Sync {
    fn write_to(&self, output: &mut dyn Write) -> std::io::Result<()>;
}

/// A complete or bounded-streaming HTTP response.
#[derive(Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub policy: ResponsePolicy,
    extra_headers: Vec<(String, String)>,
    representation_length: usize,
    suppress_body: bool,
    memory_permit: Option<Arc<ResponseMemoryPermit>>,
    streaming_body: Option<Arc<dyn StreamingBody>>,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("content_type", &self.content_type)
            .field("body", &self.body)
            .field("policy", &self.policy)
            .field("extra_headers", &self.extra_headers)
            .field("representation_length", &self.representation_length)
            .field("suppress_body", &self.suppress_body)
            .field("streaming", &self.streaming_body.is_some())
            .finish()
    }
}

impl PartialEq for HttpResponse {
    fn eq(&self, other: &Self) -> bool {
        self.status == other.status
            && self.content_type == other.content_type
            && self.body == other.body
            && self.policy == other.policy
            && self.extra_headers == other.extra_headers
            && self.representation_length == other.representation_length
            && self.suppress_body == other.suppress_body
            && self.streaming_body.is_some() == other.streaming_body.is_some()
    }
}

impl Eq for HttpResponse {}

impl HttpResponse {
    pub fn new(
        status: u16,
        content_type: impl Into<String>,
        body: impl Into<Vec<u8>>,
        policy: ResponsePolicy,
    ) -> Self {
        let content_type = content_type.into();
        let content_type = if content_type.contains(['\r', '\n']) {
            "application/octet-stream".to_string()
        } else {
            content_type
        };
        let body = body.into();
        let representation_length = body.len();
        Self {
            status,
            content_type,
            body,
            policy,
            extra_headers: Vec::new(),
            representation_length,
            suppress_body: false,
            memory_permit: None,
            streaming_body: None,
        }
    }

    pub fn text(status: u16, message: impl Into<String>) -> Self {
        Self::new(
            status,
            "text/plain; charset=utf-8",
            message.into().into_bytes(),
            ResponsePolicy::TRUSTED,
        )
    }

    /// Adds a non-policy header. CR/LF and policy-owned header names are rejected.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        let value = value.into();
        if valid_extra_header(&name, &value) {
            self.extra_headers.push((name, value));
        }
        self
    }

    /// Sets the length of the selected representation independently from the transmitted body.
    pub fn with_representation_length(mut self, length: usize) -> Self {
        self.representation_length = length;
        self
    }

    pub fn with_memory_permit(mut self, permit: Arc<ResponseMemoryPermit>) -> Self {
        self.memory_permit = Some(permit);
        self
    }

    pub fn with_streaming_body(mut self, length: usize, body: Arc<dyn StreamingBody>) -> Self {
        self.body.clear();
        self.representation_length = length;
        self.streaming_body = Some(body);
        self
    }

    /// Suppresses the response body while retaining the representation length, as required by HEAD.
    pub fn without_body(mut self) -> Self {
        self.suppress_body = true;
        self
    }

    pub fn write_to(&self, output: &mut impl Write) -> std::io::Result<()> {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
             Cache-Control: no-store\r\nX-DNS-Prefetch-Control: off\r\n",
            self.status,
            status_reason(self.status),
            self.content_type,
            self.representation_length
        );
        match self.policy.frame {
            FramePolicy::Deny => head.push_str("X-Frame-Options: DENY\r\n"),
            FramePolicy::SameOrigin => head.push_str("X-Frame-Options: SAMEORIGIN\r\n"),
            FramePolicy::Content => {}
        }
        if self.policy.cors == CorsPolicy::AnyOrigin {
            head.push_str("Access-Control-Allow-Origin: *\r\n");
        }
        for (name, value) in &self.extra_headers {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("Connection: close\r\n\r\n");
        output.write_all(head.as_bytes())?;
        if !self.suppress_body {
            if let Some(body) = &self.streaming_body {
                body.write_to(output)?;
            } else {
                output.write_all(&self.body)?;
            }
        }
        output.flush()
    }
}

fn valid_extra_header(name: &str, value: &str) -> bool {
    const OWNED: &[&str] = &[
        "content-length",
        "content-type",
        "connection",
        "x-content-type-options",
        "referrer-policy",
        "cache-control",
        "x-dns-prefetch-control",
        "x-frame-options",
        "access-control-allow-origin",
    ];
    !name.is_empty()
        && !name.contains(['\r', '\n', ':'])
        && !value.contains(['\r', '\n'])
        && !OWNED.iter().any(|owned| name.eq_ignore_ascii_case(owned))
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

pub type Authenticator = dyn Fn(&HttpRequest) -> Result<(), HttpResponse> + Send + Sync + 'static;
pub type Dispatcher = dyn Fn(&HttpRequest) -> HttpResponse + Send + Sync + 'static;

/// A loopback-only listener with bounded parsing and caller-provided auth/dispatch.
pub struct LoopbackServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    active_connections: Arc<AtomicUsize>,
    workers: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl LoopbackServer {
    pub fn start(
        limits: ConnectionLimits,
        authenticate: Arc<Authenticator>,
        dispatch: Arc<Dispatcher>,
    ) -> std::io::Result<Self> {
        if limits.max_header_bytes == 0 || limits.max_connections == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "HTTP header and connection limits must be nonzero",
            ));
        }
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let active_connections = Arc::new(AtomicUsize::new(0));
        let workers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_active = Arc::clone(&active_connections);
        let thread_workers = Arc::clone(&workers);
        let accept_thread = thread::Builder::new()
            .name(format!("web-local-{}", addr.port()))
            .spawn(move || {
                accept_loop(
                    listener,
                    limits,
                    authenticate,
                    dispatch,
                    thread_shutdown,
                    thread_active,
                    thread_workers,
                );
            })?;
        Ok(Self {
            addr,
            shutdown,
            active_connections,
            workers,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn active_connections(&self) -> usize {
        self.active_connections.load(Ordering::SeqCst)
    }

    pub fn is_running(&self) -> bool {
        !self.shutdown.load(Ordering::SeqCst)
    }

    pub fn shutdown(&mut self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
        let workers = std::mem::take(
            &mut *self
                .workers
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        for worker in workers {
            let _ = worker.join();
        }
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ConnectionPermit(Arc<AtomicUsize>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(
    listener: TcpListener,
    limits: ConnectionLimits,
    authenticate: Arc<Authenticator>,
    dispatch: Arc<Dispatcher>,
    shutdown: Arc<AtomicBool>,
    active_connections: Arc<AtomicUsize>,
    workers: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
) {
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                // On Windows an accepted socket inherits the listener's non-blocking mode, which
                // would turn the first read into an immediate WouldBlock (a false 408); reads
                // are bounded by their own timeouts instead.
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let admitted = active_connections
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                        (count < limits.max_connections).then_some(count + 1)
                    })
                    .is_ok();
                if !admitted {
                    let _ = stream.set_write_timeout(Some(limits.write_timeout));
                    let _ = HttpResponse::text(503, "too many concurrent connections")
                        .write_to(&mut stream);
                    continue;
                }
                let permit = ConnectionPermit(Arc::clone(&active_connections));
                let authenticate = Arc::clone(&authenticate);
                let dispatch = Arc::clone(&dispatch);
                if let Ok(worker) = thread::Builder::new()
                    .name("web-local-connection".into())
                    .spawn(move || {
                        let _permit = permit;
                        handle_connection(
                            &mut stream,
                            limits,
                            authenticate.as_ref(),
                            dispatch.as_ref(),
                        );
                    })
                {
                    let mut workers = workers.lock().unwrap_or_else(|error| error.into_inner());
                    let mut index = 0;
                    while index < workers.len() {
                        if workers[index].is_finished() {
                            let finished = workers.swap_remove(index);
                            let _ = finished.join();
                        } else {
                            index += 1;
                        }
                    }
                    workers.push(worker);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) if shutdown.load(Ordering::SeqCst) => break,
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn handle_connection(
    stream: &mut TcpStream,
    limits: ConnectionLimits,
    authenticate: &Authenticator,
    dispatch: &Dispatcher,
) {
    let _ = stream.set_write_timeout(Some(limits.write_timeout));
    let deadline = Instant::now() + limits.read_timeout;
    let response = match read_http_headers(stream, limits, deadline) {
        Ok((mut request, content_length)) => match authenticate(&request) {
            Err(response) => response,
            Ok(()) => match read_http_body(stream, content_length, deadline) {
                Ok(body) => {
                    request.body = body;
                    dispatch(&request)
                }
                Err(response) => response,
            },
        },
        Err(response) => response,
    };
    let _ = response.write_to(stream);
}

fn read_http_headers(
    stream: &TcpStream,
    limits: ConnectionLimits,
    deadline: Instant,
) -> Result<(HttpRequest, usize), HttpResponse> {
    let mut raw = Vec::new();
    while !raw.ends_with(b"\r\n\r\n") && !raw.ends_with(b"\n\n") {
        if raw.len() >= limits.max_header_bytes {
            return Err(HttpResponse::text(431, "headers too large"));
        }
        let mut byte = [0_u8; 1];
        read_with_deadline(stream, &mut byte, deadline, "headers")?;
        raw.push(byte[0]);
    }
    let text =
        std::str::from_utf8(&raw).map_err(|_| HttpResponse::text(400, "headers are not UTF-8"))?;
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    if method.is_empty()
        || target.is_empty()
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        || parts.next().is_some()
    {
        return Err(HttpResponse::text(400, "malformed request line"));
    }
    let mut headers = HashMap::new();
    for line in lines.filter(|line| !line.is_empty()) {
        if line.starts_with([' ', '\t']) {
            return Err(HttpResponse::text(400, "folded headers are not supported"));
        }
        let Some((raw_name, raw_value)) = line.split_once(':') else {
            return Err(HttpResponse::text(400, "malformed header"));
        };
        let name = raw_name.trim().to_ascii_lowercase();
        let value = raw_value.trim().to_string();
        if name.is_empty() || headers.insert(name, value).is_some() {
            return Err(HttpResponse::text(400, "duplicate or empty header name"));
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err(HttpResponse::text(
            400,
            "Transfer-Encoding is not supported",
        ));
    }
    let content_length = match headers.get("content-length") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| HttpResponse::text(400, "invalid Content-Length"))?,
        None => 0,
    };
    if content_length > limits.max_body_bytes {
        return Err(HttpResponse::text(413, "request body too large"));
    }
    Ok((
        HttpRequest {
            method: method.to_string(),
            target: target.to_string(),
            version: version.to_string(),
            headers,
            body: Vec::new(),
        },
        content_length,
    ))
}

fn read_http_body(
    stream: &TcpStream,
    content_length: usize,
    deadline: Instant,
) -> Result<Vec<u8>, HttpResponse> {
    let mut body = vec![0; content_length];
    let mut offset = 0;
    while offset < body.len() {
        offset += read_with_deadline(stream, &mut body[offset..], deadline, "request body")?;
    }
    Ok(body)
}

fn read_with_deadline(
    mut stream: &TcpStream,
    buffer: &mut [u8],
    deadline: Instant,
    part: &str,
) -> Result<usize, HttpResponse> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HttpResponse::text(408, format!("{part} timed out")));
    }
    let _ = stream.set_read_timeout(Some(remaining));
    match stream.read(buffer) {
        Ok(0) => Err(HttpResponse::text(400, format!("incomplete {part}"))),
        Ok(read) => Ok(read),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            Err(HttpResponse::text(408, format!("{part} timed out")))
        }
        Err(_) => Err(HttpResponse::text(400, format!("failed to read {part}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn tiny_limits() -> ConnectionLimits {
        ConnectionLimits {
            max_header_bytes: 128,
            max_body_bytes: 4,
            max_connections: 1,
            read_timeout: Duration::from_millis(120),
            write_timeout: Duration::from_secs(1),
        }
    }

    fn request(server: &LoopbackServer, bytes: &[u8]) -> String {
        let mut stream = TcpStream::connect(server.addr()).unwrap();
        stream.write_all(bytes).unwrap();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut response = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => response.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(error) => panic!("failed to read response: {error}"),
            }
        }
        String::from_utf8(response).unwrap()
    }

    fn server(
        limits: ConnectionLimits,
        auth: impl Fn(&HttpRequest) -> Result<(), HttpResponse> + Send + Sync + 'static,
        dispatch: impl Fn(&HttpRequest) -> HttpResponse + Send + Sync + 'static,
    ) -> LoopbackServer {
        LoopbackServer::start(limits, Arc::new(auth), Arc::new(dispatch)).unwrap()
    }

    #[test]
    fn parser_enforces_header_and_body_caps() {
        let server = server(tiny_limits(), |_| Ok(()), |_| HttpResponse::text(200, "ok"));
        let oversized_header = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(200));
        assert!(request(&server, oversized_header.as_bytes()).starts_with("HTTP/1.1 431"));
        assert!(request(
            &server,
            b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\n12345"
        )
        .starts_with("HTTP/1.1 413"));
    }

    #[test]
    fn parser_rejects_ambiguous_framing() {
        let server = server(tiny_limits(), |_| Ok(()), |_| HttpResponse::text(200, "ok"));
        assert!(request(
            &server,
            b"POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx"
        )
        .starts_with("HTTP/1.1 400"));
        assert!(request(
            &server,
            b"POST / HTTP/1.1\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\nx"
        )
        .starts_with("HTTP/1.1 400"));
    }

    #[test]
    fn socket_timeout_and_connection_cap_release_resources() {
        let mut limits = tiny_limits();
        // Windows scheduling can consume most of a 120 ms timeout before this thread observes the
        // accepted connection. Keep the timeout finite but leave enough time to test the cap.
        limits.read_timeout = Duration::from_millis(500);
        let server = server(limits, |_| Ok(()), |_| HttpResponse::text(200, "ok"));
        let mut stalled = TcpStream::connect(server.addr()).unwrap();
        stalled.write_all(b"GET / HTTP/1.1\r\nX: waiting").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.active_connections() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.active_connections(), 1);
        assert!(request(&server, b"GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 503"));
        thread::sleep(Duration::from_millis(650));
        let mut ignored = String::new();
        let _ = stalled.read_to_string(&mut ignored);
        assert!(request(&server, b"GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn authentication_precedes_dispatch() {
        let dispatches = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&dispatches);
        let server = server(
            tiny_limits(),
            |request| {
                if request.header("authorization") == Some("yes") {
                    Ok(())
                } else {
                    Err(HttpResponse::text(401, "no"))
                }
            },
            move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                HttpResponse::text(200, "ok")
            },
        );
        assert!(request(&server, b"GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 401"));
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);
        assert!(
            request(&server, b"GET / HTTP/1.1\r\nAuthorization: yes\r\n\r\n")
                .starts_with("HTTP/1.1 200")
        );
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn shutdown_stops_the_listener() {
        let mut server = server(tiny_limits(), |_| Ok(()), |_| HttpResponse::text(200, "ok"));
        let addr = server.addr();
        server.shutdown();
        assert!(!server.is_running());
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_err());
    }

    #[test]
    fn request_deadline_is_absolute_and_auth_precedes_body_read() {
        let dispatches = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&dispatches);
        let mut limits = tiny_limits();
        limits.read_timeout = Duration::from_millis(500);
        let server = server(
            limits,
            |_| Err(HttpResponse::text(401, "no")),
            move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                HttpResponse::text(200, "unexpected")
            },
        );
        let started = Instant::now();
        let mut slow = TcpStream::connect(server.addr()).unwrap();
        // Stop writing before the absolute deadline. Continuing to write after the server's 408
        // can make Windows reset the connection and discard the already-sent response.
        for byte in b"GET " {
            slow.write_all(&[*byte]).unwrap();
            thread::sleep(Duration::from_millis(100));
        }
        let mut response = String::new();
        let _ = slow.read_to_string(&mut response);
        assert!(started.elapsed() < Duration::from_millis(700));
        assert!(response.starts_with("HTTP/1.1 408"));
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);

        let response = request(&server, b"POST / HTTP/1.1\r\nContent-Length: 4\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 401"));
    }

    #[test]
    fn pdf_get_head_and_range_responses_have_independent_wire_bodies_and_lengths() {
        let pdf = b"%PDF-1.7\nbody\n%%EOF";
        let mut get = Vec::new();
        HttpResponse::new(200, "application/pdf", pdf, ResponsePolicy::CONTENT)
            .write_to(&mut get)
            .unwrap();
        assert!(get.ends_with(pdf));

        let mut head = Vec::new();
        HttpResponse::new(200, "application/pdf", Vec::new(), ResponsePolicy::CONTENT)
            .with_representation_length(pdf.len())
            .without_body()
            .write_to(&mut head)
            .unwrap();
        let head = String::from_utf8(head).unwrap();
        assert!(head.contains(&format!("Content-Length: {}\r\n", pdf.len())));
        assert!(head.ends_with("\r\n\r\n"));

        let mut range = Vec::new();
        HttpResponse::new(206, "application/pdf", &pdf[..5], ResponsePolicy::CONTENT)
            .with_header("Content-Range", format!("bytes 0-4/{}", pdf.len()))
            .write_to(&mut range)
            .unwrap();
        let range = String::from_utf8(range).unwrap();
        assert!(range.starts_with("HTTP/1.1 206 Partial Content\r\n"));
        assert!(range.contains(&format!("Content-Range: bytes 0-4/{}\r\n", pdf.len())));
        assert!(range.ends_with("%PDF-"));
    }

    #[test]
    fn response_profiles_separate_framing_and_cors() {
        let mut trusted = Vec::new();
        HttpResponse::new(
            200,
            "text/html\r\nInjected: no",
            b"trusted".to_vec(),
            ResponsePolicy::TRUSTED,
        )
        .with_header("Access-Control-Allow-Origin", "*")
        .with_header("X-Frame-Options", "SAMEORIGIN")
        .write_to(&mut trusted)
        .unwrap();
        let trusted = String::from_utf8(trusted).unwrap();
        assert!(trusted.contains("Content-Type: application/octet-stream\r\n"));
        assert!(!trusted.contains("Injected: no"));
        assert!(trusted.contains("X-Frame-Options: DENY\r\n"));
        assert!(!trusted.contains("Access-Control-Allow-Origin"));

        let mut content = Vec::new();
        HttpResponse::new(
            200,
            "text/html",
            b"content".to_vec(),
            ResponsePolicy::CONTENT,
        )
        .write_to(&mut content)
        .unwrap();
        let content = String::from_utf8(content).unwrap();
        assert!(!content.contains("X-Frame-Options"));
        assert!(!content.contains("Access-Control-Allow-Origin"));

        let mut public_content = Vec::new();
        HttpResponse::new(
            200,
            "text/html",
            b"content".to_vec(),
            ResponsePolicy::CONTENT_WITH_PUBLIC_READ_CORS,
        )
        .write_to(&mut public_content)
        .unwrap();
        let public_content = String::from_utf8(public_content).unwrap();
        assert!(!public_content.contains("X-Frame-Options"));
        assert!(public_content.contains("Access-Control-Allow-Origin: *\r\n"));
    }
}
