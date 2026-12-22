//! Offline OAuth public-client simulation: PKCE S256 loopback flow and RFC 8628 polling.
//! All data is synthetic. Nothing here contacts or authenticates to any real service.
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::Duration;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

#[cfg(test)]
const RFC7636_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
#[cfg(test)]
const RFC7636_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
pub const DEFAULT_INTERVAL: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowError {
    Io,
    Redirect,
    Request,
    StateMismatch,
    Replay,
    Denied,
    InvalidGrant,
    TooEarly(u64),
    Expired,
    Cancelled,
    Consumed,
    Finished,
}

impl From<std::io::Error> for FlowError {
    fn from(_: std::io::Error) -> Self {
        FlowError::Io
    }
}

pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_verifier() -> Zeroizing<String> {
    let mut raw = Zeroizing::new([0u8; 32]);
    raw[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    raw[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    Zeroizing::new(URL_SAFE_NO_PAD.encode(&raw[..]))
}

/// Accepts only `http://127.0.0.1:<ephemeral>/callback`.
pub fn validate_redirect(uri: &str) -> Result<u16, FlowError> {
    let url = Url::parse(uri).map_err(|_| FlowError::Redirect)?;
    let host_ok = matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST);
    let shape_ok = url.scheme() == "http"
        && url.path() == "/callback"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    match url.port() {
        Some(p)
            if host_ok
                && shape_ok
                && p >= 1024
                && uri == format!("http://127.0.0.1:{p}/callback") =>
        {
            Ok(p)
        }
        _ => Err(FlowError::Redirect),
    }
}

pub fn bind_loopback() -> Result<(TcpListener, u16), FlowError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    match listener.local_addr()? {
        SocketAddr::V4(a) if *a.ip() == Ipv4Addr::LOCALHOST && a.port() >= 1024 => {
            let port = a.port();
            Ok((listener, port))
        }
        _ => Err(FlowError::Redirect),
    }
}

/// Parses a mock request line `GET /callback?code=..&state=.. HTTP/1.x`.
pub fn parse_callback(raw: &str) -> Result<(String, String), FlowError> {
    let line = raw.lines().next().ok_or(FlowError::Request)?;
    let mut parts = line.split(' ');
    let (Some("GET"), Some(target), Some(ver), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(FlowError::Request);
    };
    if !matches!(ver, "HTTP/1.0" | "HTTP/1.1")
        || target.contains('#')
        || !target.starts_with("/callback?")
    {
        return Err(FlowError::Request);
    }
    let url = Url::parse("http://127.0.0.1/")
        .and_then(|b| b.join(target))
        .map_err(|_| FlowError::Request)?;
    if url.path() != "/callback" {
        return Err(FlowError::Request);
    }
    let (mut code, mut state) = (None, None);
    for (k, v) in url.query_pairs() {
        let slot = match k.as_ref() {
            "code" => &mut code,
            "state" => &mut state,
            "error" => return Err(FlowError::Denied),
            _ => continue,
        };
        if slot.replace(v.into_owned()).is_some() {
            return Err(FlowError::Request);
        }
    }
    match (code, state) {
        (Some(c), Some(s)) if !c.is_empty() && !s.is_empty() => Ok((c, s)),
        _ => Err(FlowError::Request),
    }
}

pub struct BrowserClient {
    state: String,
    verifier: Zeroizing<String>,
    redirect: String,
    consumed: bool,
}

impl BrowserClient {
    pub fn new(redirect: &str) -> Result<Self, FlowError> {
        validate_redirect(redirect)?;
        let state = Uuid::new_v4().simple().to_string();
        Ok(Self {
            state,
            verifier: random_verifier(),
            redirect: redirect.to_owned(),
            consumed: false,
        })
    }
    pub fn state(&self) -> &str {
        &self.state
    }
    pub fn challenge(&self) -> String {
        pkce_challenge(&self.verifier)
    }
    pub fn receive(&mut self, raw: &str) -> Result<String, FlowError> {
        if self.consumed {
            return Err(FlowError::Replay);
        }
        let (code, state) = parse_callback(raw)?;
        if state != self.state {
            return Err(FlowError::StateMismatch);
        }
        self.consumed = true;
        Ok(code)
    }
    pub fn exchange(&self, server: &mut MockAuthServer, code: &str) -> Result<u64, FlowError> {
        server.redeem(code, &self.verifier, &self.redirect)
    }
}

/// In-process mock authorization server; PKCE verification happens here.
#[derive(Default)]
pub struct MockAuthServer {
    codes: HashMap<String, (String, String)>,
    sessions: u64,
}

impl MockAuthServer {
    pub fn authorize(
        &mut self,
        challenge: &str,
        method: &str,
        redirect: &str,
    ) -> Result<String, FlowError> {
        validate_redirect(redirect)?;
        if method != "S256" || challenge.len() != 43 {
            return Err(FlowError::InvalidGrant);
        }
        let code = Uuid::new_v4().simple().to_string();
        self.codes
            .insert(code.clone(), (challenge.to_owned(), redirect.to_owned()));
        Ok(code)
    }
    pub fn redeem(&mut self, code: &str, verifier: &str, redirect: &str) -> Result<u64, FlowError> {
        let (challenge, bound) = self.codes.remove(code).ok_or(FlowError::InvalidGrant)?;
        let len_ok = (43..=128).contains(&verifier.len());
        if !len_ok || bound != redirect || pkce_challenge(verifier) != challenge {
            return Err(FlowError::InvalidGrant);
        }
        self.sessions += 1;
        Ok(self.sessions)
    }
}

fn run_browser() -> Result<(), FlowError> {
    let (listener, port) = bind_loopback()?;
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let mut client = BrowserClient::new(&redirect)?;
    let mut server = MockAuthServer::default();
    let code = server.authorize(&client.challenge(), "S256", &redirect)?;
    let request = format!(
        "GET /callback?code={code}&state={} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n",
        client.state()
    );
    let mut browser = TcpStream::connect_timeout(&listener.local_addr()?, Duration::from_secs(2))?;
    browser.set_write_timeout(Some(Duration::from_secs(2)))?;
    browser.write_all(request.as_bytes())?;
    let (stream, peer) = listener.accept()?;
    if peer != browser.local_addr()? {
        return Err(FlowError::Request);
    }
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut line = String::new();
    BufReader::new(stream.take(8192)).read_line(&mut line)?;
    if !line.ends_with("\r\n") {
        return Err(FlowError::Request);
    }
    let got = client.receive(&line)?;
    client.exchange(&mut server, &got)?;
    Ok(())
}

pub fn simulate_browser() -> bool {
    run_browser().is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Pending,
    SlowDown,
    RetryAfter(u64),
    Denied,
    Expired,
    Approved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Polled {
    Pending { next_at: u64 },
    Approved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Active,
    Done,
    Cancelled,
    Failed,
}

/// RFC 8628 polling scheduler on a virtual clock (relative seconds).
pub struct DevicePoller {
    interval: u64,
    next_at: u64,
    expires_at: u64,
    phase: Phase,
}

impl DevicePoller {
    pub fn new(now: u64, expires_in: u64, interval: Option<u64>) -> Self {
        let interval = interval.filter(|&i| i > 0).unwrap_or(DEFAULT_INTERVAL);
        Self {
            interval,
            next_at: now.saturating_add(interval),
            expires_at: now.saturating_add(expires_in),
            phase: Phase::Active,
        }
    }
    #[cfg(test)]
    pub fn interval(&self) -> u64 {
        self.interval
    }
    pub fn cancel(&mut self) {
        if self.phase == Phase::Active {
            self.phase = Phase::Cancelled;
        }
    }
    pub fn poll(&mut self, now: u64, server: impl FnOnce() -> Reply) -> Result<Polled, FlowError> {
        match self.phase {
            Phase::Done => return Err(FlowError::Consumed),
            Phase::Cancelled => return Err(FlowError::Cancelled),
            Phase::Failed => return Err(FlowError::Finished),
            Phase::Active => {}
        }
        if now >= self.expires_at {
            self.phase = Phase::Failed;
            return Err(FlowError::Expired);
        }
        if now < self.next_at {
            return Err(FlowError::TooEarly(self.next_at - now));
        }
        let wait = match server() {
            Reply::Pending => self.interval,
            Reply::SlowDown => {
                self.interval = self.interval.saturating_add(5);
                self.interval
            }
            Reply::RetryAfter(s) => s.max(self.interval),
            failure @ (Reply::Denied | Reply::Expired) => {
                self.phase = Phase::Failed;
                return Err(if failure == Reply::Denied {
                    FlowError::Denied
                } else {
                    FlowError::Expired
                });
            }
            Reply::Approved => {
                self.phase = Phase::Done;
                return Ok(Polled::Approved);
            }
        };
        self.next_at = now.saturating_add(wait);
        Ok(Polled::Pending {
            next_at: self.next_at,
        })
    }
}

pub fn simulate_device(cancel: &std::sync::atomic::AtomicBool) -> bool {
    // Jump to the next allowed poll. The simulator never sleeps in real time.
    let mut poller = DevicePoller::new(0, 60, None);
    let mut now = poller.next_at;
    let mut responses = [
        Reply::Pending,
        Reply::SlowDown,
        Reply::RetryAfter(12),
        Reply::Approved,
    ]
    .into_iter();
    loop {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            poller.cancel();
        }
        match poller.poll(now, || responses.next().unwrap_or(Reply::Expired)) {
            Ok(Polled::Pending { next_at }) => now = next_at,
            Ok(Polled::Approved) => return true,
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const R: &str = "http://127.0.0.1:49152/callback";

    #[test]
    fn pkce_vector_and_randomness() {
        assert_eq!(pkce_challenge(RFC7636_VERIFIER), RFC7636_CHALLENGE);
        let (a, b) = (
            BrowserClient::new(R).unwrap(),
            BrowserClient::new(R).unwrap(),
        );
        assert_eq!(a.verifier.len(), 43);
        assert!(a
            .verifier
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
        assert_ne!(a.state(), b.state());
        assert_ne!(a.challenge(), b.challenge());
    }

    #[test]
    fn redirect_rules() {
        assert_eq!(validate_redirect(R), Ok(49152));
        for bad in [
            "http://localhost:49152/callback",
            "http://127.1:49152/callback",
            "http://0.0.0.0:49152/callback",
            "https://127.0.0.1:49152/callback",
            "http://127.0.0.1/callback",
            "http://127.0.0.1:80/callback",
            "http://[::1]:49152/callback",
            "http://127.0.0.1:49152/other",
            "http://127.0.0.1:49152/callback?x=1",
            "http://u@127.0.0.1:49152/callback",
        ] {
            assert_eq!(validate_redirect(bad), Err(FlowError::Redirect), "{bad}");
        }
        let (_l, port) = bind_loopback().unwrap();
        assert!(validate_redirect(&format!("http://127.0.0.1:{port}/callback")).is_ok());
    }

    #[test]
    fn callback_parsing() {
        assert_eq!(
            parse_callback("GET /callback?code=c&state=s HTTP/1.1\r\n"),
            Ok(("c".into(), "s".into()))
        );
        for bad in [
            "POST /callback?code=c&state=s HTTP/1.1",
            "GET /callback?code=c&state=s&state=t HTTP/1.1",
            "GET /callback?state=s HTTP/1.1",
            "GET /other?code=c&state=s HTTP/1.1",
            "GET /callback?code=c&state=s",
            "",
        ] {
            assert_eq!(parse_callback(bad), Err(FlowError::Request), "{bad}");
        }
        assert_eq!(
            parse_callback("GET /callback?error=access_denied&state=s HTTP/1.1"),
            Err(FlowError::Denied)
        );
    }

    #[test]
    fn client_state_and_replay() {
        let mut c = BrowserClient::new(R).unwrap();
        assert_eq!(
            c.receive("GET /callback?code=c&state=wrong HTTP/1.1"),
            Err(FlowError::StateMismatch)
        );
        let ok = format!("GET /callback?code=c&state={} HTTP/1.1", c.state());
        assert_eq!(c.receive(&ok), Ok("c".into()));
        assert_eq!(c.receive(&ok), Err(FlowError::Replay));
    }

    #[test]
    fn server_verifies_pkce() {
        let mut s = MockAuthServer::default();
        assert_eq!(
            s.authorize(RFC7636_VERIFIER, "plain", R),
            Err(FlowError::InvalidGrant)
        );
        let code = s.authorize(RFC7636_CHALLENGE, "S256", R).unwrap();
        assert_eq!(
            s.redeem(&code, &"x".repeat(43), R),
            Err(FlowError::InvalidGrant)
        );
        assert_eq!(
            s.redeem(&code, RFC7636_VERIFIER, R),
            Err(FlowError::InvalidGrant)
        );
        let code = s.authorize(RFC7636_CHALLENGE, "S256", R).unwrap();
        assert_eq!(
            s.redeem(&code, RFC7636_VERIFIER, "http://127.0.0.1:49153/callback"),
            Err(FlowError::InvalidGrant)
        );
        let code = s.authorize(RFC7636_CHALLENGE, "S256", R).unwrap();
        assert_eq!(s.redeem(&code, RFC7636_VERIFIER, R), Ok(1));
    }

    #[test]
    fn device_schedule() {
        let mut p = DevicePoller::new(100, 30, Some(0));
        assert_eq!(p.interval(), DEFAULT_INTERVAL);
        assert_eq!(p.poll(102, || Reply::Pending), Err(FlowError::TooEarly(3)));
        assert_eq!(
            p.poll(105, || Reply::SlowDown),
            Ok(Polled::Pending { next_at: 115 })
        );
        assert_eq!(p.interval(), 10);
        assert_eq!(
            p.poll(115, || Reply::RetryAfter(3)),
            Ok(Polled::Pending { next_at: 125 })
        );
        assert_eq!(
            p.poll(125, || Reply::Pending),
            Ok(Polled::Pending { next_at: 135 })
        );
        assert_eq!(p.poll(135, || Reply::Pending), Err(FlowError::Expired));
        assert_eq!(p.poll(136, || Reply::Approved), Err(FlowError::Finished));
    }

    #[test]
    fn device_terminal_states() {
        let mut d = DevicePoller::new(0, 60, Some(2));
        assert_eq!(
            d.poll(2, || Reply::RetryAfter(20)),
            Ok(Polled::Pending { next_at: 22 })
        );
        assert_eq!(d.poll(22, || Reply::Denied), Err(FlowError::Denied));
        let mut e = DevicePoller::new(0, 60, None);
        assert_eq!(e.poll(5, || Reply::Expired), Err(FlowError::Expired));
        let mut c = DevicePoller::new(0, 60, None);
        c.cancel();
        assert_eq!(c.poll(5, || Reply::Approved), Err(FlowError::Cancelled));
        let mut ok = DevicePoller::new(0, 60, None);
        assert_eq!(ok.poll(5, || Reply::Approved), Ok(Polled::Approved));
        ok.cancel();
        assert_eq!(ok.poll(10, || Reply::Approved), Err(FlowError::Consumed));
    }

    #[test]
    fn end_to_end_simulations() {
        assert!(simulate_browser());
        assert!(simulate_device(&false.into()));
        assert!(!simulate_device(&true.into()));
    }
}
