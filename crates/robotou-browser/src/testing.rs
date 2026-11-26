//! A local HTTP server for tests, also used by the app's tests through the `testing` feature. It
//! binds 127.0.0.1 only, answers each connection with the handler's reply and closes it. Big bodies
//! are written lazily, so no large fixture lives in the repository or in memory.
//!
//! [`install_test_agent`] makes every [`crate::Fetcher::new`] use an agent that ignores proxy
//! variables, so 127.0.0.1 is reached directly.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::thread;

/// A request as the test server saw it.
pub struct Req {
    pub method: String,
    /// Path and query, as sent on the request line.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

enum Payload {
    Bytes(Vec<u8>),
    Filled { len: usize, byte: u8 },
}

/// The handler's answer.
pub struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    payload: Payload,
}

impl Reply {
    pub fn bytes(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            payload: Payload::Bytes(body),
        }
    }

    /// A `text/html` reply in UTF-8.
    pub fn text(status: u16, body: &str) -> Self {
        Self::bytes(status, body.as_bytes().to_vec())
            .with_header("content-type", "text/html; charset=utf-8")
    }

    /// A redirect with a `Location` header and an empty body.
    pub fn redirect(status: u16, location: &str) -> Self {
        Self::bytes(status, Vec::new()).with_header("location", location)
    }

    /// `len` copies of `byte`, generated while writing.
    pub fn filled(status: u16, len: usize, byte: u8) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "text/plain".into())],
            payload: Payload::Filled { len, byte },
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// Starts the server on a free port and returns its base URL, `http://127.0.0.1:<port>`.
pub fn serve(handler: impl Fn(&Req) -> Reply + Send + 'static) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test port");
    let addr = listener.local_addr().expect("local addr");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let req = read_request(&stream);
            let reply = handler(&req);
            write_reply(&mut stream, reply);
        }
    });
    format!("http://{addr}")
}

/// An agent that ignores proxy environment variables, so 127.0.0.1 is reached directly.
pub fn test_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build(),
    )
}

/// The agent [`crate::Fetcher::new`] uses from now on, in place of the default one. Idempotent.
pub fn install_test_agent() {
    let _ = crate::fetch::TEST_AGENT.set(test_agent());
}

fn read_request(stream: &TcpStream) -> Req {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut line = String::new();
    let _ = reader.read_line(&mut line);
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.trim_end().split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    let _ = reader.read_exact(&mut body);
    Req {
        method,
        target,
        headers,
        body,
    }
}

fn write_reply(stream: &mut TcpStream, reply: Reply) {
    let len = match &reply.payload {
        Payload::Bytes(b) => b.len(),
        Payload::Filled { len, .. } => *len,
    };
    let mut head = format!("HTTP/1.1 {} Test\r\n", reply.status);
    for (k, v) in &reply.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {len}\r\nconnection: close\r\n\r\n"
    ));
    // Errors are ignored: a client may hang up early, for instance after the body cap.
    let _ = stream.write_all(head.as_bytes());
    match reply.payload {
        Payload::Bytes(b) => {
            let _ = stream.write_all(&b);
        }
        Payload::Filled { len, byte } => {
            let chunk = vec![byte; 64 * 1024];
            let mut left = len;
            while left > 0 {
                let n = left.min(chunk.len());
                if stream.write_all(&chunk[..n]).is_err() {
                    break;
                }
                left -= n;
            }
        }
    }
    let _ = stream.flush();
}
