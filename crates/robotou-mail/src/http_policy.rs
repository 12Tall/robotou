//! A single anonymous HTTPS exchange for List-Unsubscribe. No ambient
//! client, connection pool, proxy, retry, redirect or response body.
use crate::unsubscribe::Outcome;
use std::{
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(crate) const FORM: &str = "List-Unsubscribe=One-Click";
const TOTAL: Duration = Duration::from_secs(12);
const STEP: Duration = Duration::from_secs(4);
const MAX_ADDRESSES: usize = 32;

pub(crate) struct Endpoint {
    pub host: String,
    target: Zeroizing<String>,
}
impl Endpoint {
    pub fn parse(input: &str) -> Option<Self> {
        if input.len() > 2048
            || !input.is_ascii()
            || input.bytes().any(|b| b <= 32 || b == 127)
            || input.contains(['#', '\\', '<', '>', '"'])
        {
            return None;
        }
        let (scheme, rest) = input.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let authority = &rest[..end];
        let host = authority
            .strip_suffix(":443")
            .unwrap_or(authority)
            .to_ascii_lowercase();
        if host.len() > 253
            || !host.contains('.')
            || host.split('.').any(|s| {
                s.is_empty()
                    || s.len() > 63
                    || s.starts_with('-')
                    || s.ends_with('-')
                    || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            || [
                "localhost",
                "local",
                "internal",
                "home.arpa",
                "onion",
                "invalid",
            ]
            .iter()
            .any(|zone| host == *zone || host.ends_with(&format!(".{zone}")))
        {
            return None;
        }
        // Also reject alternate numeric IPv4 spellings accepted by URL parsers.
        let url = url::Url::parse(input).ok()?;
        if !matches!(url.host(),Some(url::Host::Domain(d)) if d==host) {
            return None;
        }
        let raw = &rest[end..];
        let target = if raw.starts_with('/') {
            raw.to_owned()
        } else {
            format!("/{raw}")
        };
        if target != url[url::Position::BeforePath..] {
            return None;
        }
        for (i, b) in target.bytes().enumerate() {
            if b == b'%' {
                let hex = target.get(i + 1..i + 3)?;
                if !hex.bytes().all(|v| v.is_ascii_hexdigit())
                    || matches!(u8::from_str_radix(hex, 16).ok()?, 0 | 10 | 13)
                {
                    return None;
                }
            }
        }
        Some(Self {
            host,
            target: Zeroizing::new(target),
        })
    }
    fn request(&self) -> Zeroizing<String> {
        Zeroizing::new(format!("POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{FORM}",self.target.as_str(),self.host,FORM.len()))
    }
}

// Conservative subset of global unicast. Exclude the IANA special-use
// registries, including documentation, translation and transition space.
pub(crate) fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 31, 196, _]
                | [192, 52, 193, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [192, 175, 48, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [a, b, c, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b, c),
                    (0x2001, 0..=0x1ff | 0xdb8, _)
                        | (0x2002, _, _)
                        | (0x2620, 0x4f, 0x8000)
                        | (0x3fff, 0..=0xfff, _)
                )
        }
    }
}

fn remaining(end: Instant) -> io::Result<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .map(|d| d.min(STEP))
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

pub(crate) trait Transport {
    type Stream: Read + Write;
    fn resolve(&self, host: &str, end: Instant) -> Option<Vec<IpAddr>>;
    fn connect(&self, addr: SocketAddr, host: &str, end: Instant) -> Option<Self::Stream>;
}

pub(crate) struct Direct;
pub(crate) struct TimedSocket(TcpStream, Instant);
impl Read for TimedSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.set_read_timeout(Some(remaining(self.1)?))?;
        self.0.read(buf)
    }
}
impl Write for TimedSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.set_write_timeout(Some(remaining(self.1)?))?;
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
impl Transport for Direct {
    type Stream = rustls::StreamOwned<rustls::ClientConnection, TimedSocket>;
    fn resolve(&self, host: &str, end: Instant) -> Option<Vec<IpAddr>> {
        // getaddrinfo cannot be cancelled portably. Bound outstanding work
        // as well as the caller's wait. The resolver can never connect.
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        let (tx, rx) = std::sync::mpsc::channel();
        let name = format!("{host}.");
        ACTIVE
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < 4).then_some(n + 1)
            })
            .ok()?;
        if std::thread::Builder::new()
            .name("mail DNS".into())
            .spawn(move || {
                let ips = (name.as_str(), 443)
                    .to_socket_addrs()
                    .ok()
                    .map(|all| all.take(MAX_ADDRESSES + 1).map(|s| s.ip()).collect());
                ACTIVE.fetch_sub(1, Ordering::Release);
                let _ = tx.send(ips);
            })
            .is_err()
        {
            ACTIVE.fetch_sub(1, Ordering::Release);
            return None;
        }
        rx.recv_timeout(remaining(end).ok()?).ok()?
    }
    fn connect(&self, addr: SocketAddr, host: &str, end: Instant) -> Option<Self::Stream> {
        let mut socket = TimedSocket(
            TcpStream::connect_timeout(&addr, remaining(end).ok()?).ok()?,
            end,
        );
        let mut config = (*crate::net::tls_config()).clone();
        config.resumption = rustls::client::Resumption::disabled();
        let mut tls =
            rustls::ClientConnection::new(config.into(), host.to_owned().try_into().ok()?).ok()?;
        while tls.is_handshaking() {
            tls.complete_io(&mut socket).ok()?;
        }
        Some(rustls::StreamOwned::new(tls, socket))
    }
}

pub(crate) fn post(
    t: &impl Transport,
    endpoint: &Endpoint,
    valid: impl Fn() -> bool,
    claim: impl FnOnce() -> bool,
) -> Outcome {
    let end = Instant::now() + TOTAL;
    if !valid() {
        return Outcome::Denied;
    }
    let Some(addresses) = t.resolve(&endpoint.host, end) else {
        return Outcome::Unavailable;
    };
    if addresses.is_empty()
        || addresses.len() > MAX_ADDRESSES
        || !addresses.iter().all(|ip| public(*ip))
    {
        return Outcome::Denied;
    }
    if !valid() || Instant::now() >= end {
        return Outcome::Denied;
    }
    let addr = SocketAddr::new(addresses[0], 443);
    let Some(mut stream) = t.connect(addr, &endpoint.host, end) else {
        return Outcome::Unavailable;
    };
    let request = endpoint.request();
    if !valid() || Instant::now() >= end || !claim() {
        return Outcome::Denied;
    }
    if !valid() || Instant::now() >= end {
        return Outcome::Denied;
    }
    if stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.flush())
        .is_err()
    {
        return Outcome::Unknown;
    }
    let mut headers = [0u8; 8192];
    let mut used = 0;
    while used < headers.len() && Instant::now() < end {
        let Ok(n) = stream.read(&mut headers[used..]) else {
            break;
        };
        if n == 0 {
            break;
        }
        used += n;
        let mut fields = [httparse::EMPTY_HEADER; 64];
        let mut response = httparse::Response::new(&mut fields);
        match response.parse(&headers[..used]) {
            Ok(httparse::Status::Partial) => continue,
            Ok(httparse::Status::Complete(_)) => {
                return match response.code {
                    Some(200..=299) => Outcome::Accepted,
                    Some(300..=499) => Outcome::Refused,
                    _ => Outcome::Unknown,
                }
            }
            Err(_) => break,
        }
    }
    Outcome::Unknown
}
