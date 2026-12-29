//! Bounded cleartext HTTP/1.1 GET and WebSocket client upgrade. Each call
//! has one deadline across partial reads, writes and control frames.
mod websocket;
use super::*;
use std::io::{BufRead, BufReader};

const HEAD: usize = 16 * 1024;
const BODY: usize = 1024 * 1024;

fn remaining(until: Instant) -> io::Result<Duration> {
    until
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(ErrorKind::TimedOut.into())
}
fn deadline(ms: i32) -> io::Result<Instant> {
    if ms <= 0 {
        return Err(Error::other("expected positive timeout in milliseconds"));
    }
    Ok(Instant::now() + Duration::from_millis(ms as u64))
}

#[derive(Debug)]
struct Wire {
    stream: TcpStream,
    until: Instant,
}
impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(remaining(self.until)?))?;
        self.stream.read(buf)
    }
}
impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(remaining(self.until)?))?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct Connection(BufReader<Wire>);
impl Connection {
    pub(super) fn stream(&self) -> &TcpStream {
        &self.0.get_ref().stream
    }
}

fn line(reader: &mut impl BufRead, left: &mut usize) -> io::Result<String> {
    let mut buf = Vec::new();
    let n = reader.take(*left as u64).read_until(b'\n', &mut buf)?;
    *left -= n;
    if !buf.ends_with(b"\r\n") {
        return Err(Error::other("incomplete or oversized HTTP line"));
    }
    buf.truncate(n - 2);
    if buf.iter().any(|&b| b != b'\t' && !(32..=126).contains(&b)) {
        return Err(Error::other("invalid HTTP line"));
    }
    Ok(String::from_utf8(buf).unwrap())
}

type Headers = Vec<(String, String)>;
fn headers(reader: &mut impl BufRead, left: &mut usize) -> io::Result<Headers> {
    let mut fields = vec![];
    loop {
        let s = line(reader, left)?;
        if s.is_empty() {
            return Ok(fields);
        }
        let (key, val) = s
            .split_once(':')
            .ok_or(Error::other("invalid HTTP header"))?;
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(Error::other("invalid HTTP field name"));
        }
        fields.push((key.to_ascii_lowercase(), val.trim().to_owned()));
    }
}

fn single<'a>(headers: &'a Headers, key: &str) -> io::Result<Option<&'a str>> {
    let mut items = headers.iter().filter(|(k, _)| k == key);
    let value = items.next().map(|(_, s)| s.as_str());
    if items.next().is_some() {
        return Err(Error::other("duplicate HTTP field"));
    }
    Ok(value)
}

fn body(reader: &mut impl BufRead, status: i32, fields: &Headers) -> io::Result<Vec<u8>> {
    let length = single(fields, "content-length")?;
    let encoding = single(fields, "transfer-encoding")?;
    if length.is_some() && encoding.is_some() {
        return Err(Error::other("ambiguous HTTP framing"));
    }
    if matches!(status, 204 | 304) {
        return Ok(vec![]);
    }
    let mut data = Vec::new();
    if let Some(te) = encoding {
        if !te.eq_ignore_ascii_case("chunked") {
            return Err(Error::other("unsupported transfer encoding"));
        }
        let mut left = HEAD;
        loop {
            let s = line(reader, &mut left)?;
            let hex = s.split(';').next().unwrap();
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::other("invalid HTTP chunk"));
            }
            let n =
                usize::from_str_radix(hex, 16).map_err(|_| Error::other("invalid HTTP chunk"))?;
            if n == 0 {
                headers(reader, &mut left)?;
                break;
            }
            if n > BODY - data.len() {
                return Err(Error::other("HTTP body too large"));
            }
            let offset = data.len();
            data.resize(offset + n, 0);
            reader.read_exact(&mut data[offset..])?;
            let mut end = [0; 2];
            reader.read_exact(&mut end)?;
            if end != *b"\r\n" {
                return Err(Error::other("invalid HTTP chunk ending"));
            }
        }
    } else if let Some(len) = length {
        let n = len
            .parse::<usize>()
            .map_err(|_| Error::other("invalid Content-Length"))?;
        if !len.bytes().all(|b| b.is_ascii_digit()) || n > BODY {
            return Err(Error::other("invalid or oversized Content-Length"));
        }
        data.resize(n, 0);
        reader.read_exact(&mut data)?;
    } else {
        reader.take(BODY as u64 + 1).read_to_end(&mut data)?;
        if data.len() > BODY {
            return Err(Error::other("HTTP body too large"));
        }
    }
    Ok(data)
}

fn request(host: &str, n: i32, path: &str, ms: i32, upgrade: bool) -> io::Result<Value> {
    let port = port(n)?;
    let authority = if let Ok(ip) = host.parse::<IpAddr>() {
        SocketAddr::new(ip, port).to_string()
    } else {
        if host.is_empty()
            || host.len() > 253
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.'))
        {
            return Err(Error::other("invalid HTTP host"));
        }
        format!("{host}:{port}")
    };
    if !path.starts_with('/')
        || path.len() > 4096
        || !path.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
    {
        return Err(Error::other(
            "expected an ASCII origin-form path up to 4096 bytes",
        ));
    }
    // Name resolution is synchronous. All address attempts then share one deadline.
    if ms <= 0 {
        return Err(Error::other("expected positive timeout in milliseconds"));
    }
    let addresses = (host, port).to_socket_addrs()?;
    let until = deadline(ms)?;
    let mut connected = Err(Error::other("no address for host"));
    for addr in addresses.take(64) {
        connected = TcpStream::connect_timeout(&addr, remaining(until)?);
        if connected.is_ok() {
            break;
        }
    }
    let stream = connected?;
    let mut reader = BufReader::new(Wire { stream, until });
    let key = if upgrade {
        Some(websocket::key()?)
    } else {
        None
    };
    let extra = if let Some(k) = &key {
        format!(
            "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: {k}\r\nSec-WebSocket-Version: 13"
        )
    } else {
        "Connection: close".to_owned()
    };
    write!(
        reader.get_mut(),
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\n{extra}\r\n\r\n"
    )?;
    let mut left = HEAD;
    let (status, fields) = loop {
        let status_line = line(&mut reader, &mut left)?;
        let mut pieces = status_line.split(' ');
        let version = pieces.next().unwrap();
        let code = pieces.next().unwrap_or("");
        if !matches!(version, "HTTP/1.1" | "HTTP/1.0")
            || (upgrade && version != "HTTP/1.1")
            || code.len() != 3
            || !code.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Error::other("invalid HTTP status"));
        }
        let status = code.parse::<i32>().unwrap();
        if !(100..=599).contains(&status) {
            return Err(Error::other("invalid HTTP status"));
        }
        let fields = headers(&mut reader, &mut left)?;
        if status >= 200 || status == 101 {
            break (status, fields);
        }
    };
    if let Some(key) = key {
        websocket::verify(status, &fields, &key)?;
        return Ok(Value::Socket(Socket::new(Endpoint::Web(Connection(
            reader,
        )))?));
    }
    if status == 101 {
        return Err(Error::other("unexpected HTTP upgrade"));
    }
    let data = body(&mut reader, status, &fields)?;
    let text = String::from_utf8(data).map_err(|_| Error::other("expected UTF-8 HTTP body"))?;
    Ok(object([
        ("status", Value::Int(status)),
        ("body", Value::Text(text.into())),
    ]))
}

pub(super) fn call(op: Op, args: &[Value]) -> io::Result<Value> {
    use Value::{Int, Socket as Handle, Text};
    let result = match (op, args) {
        (Op::Get | Op::Upgrade, [Text(host), Int(n), Text(path), Int(ms)]) => {
            request(host, *n, path, *ms, op == Op::Upgrade)
        }
        (Op::ReadText | Op::CloseWeb, [Handle(socket), Int(ms)]) => {
            websocket::exchange(socket, op, "", *ms)
        }
        (Op::SendText, [Handle(socket), Text(text), Int(ms)]) => {
            websocket::exchange(socket, op, text, *ms)
        }
        _ => return Err(wrong()),
    };
    result.map_err(|e| {
        if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
            Error::other("network timeout")
        } else {
            e
        }
    })
}
