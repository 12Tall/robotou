//! An MCP server reached over HTTP (MCP's "streamable HTTP"): each message is a POST, answered
//! with JSON or with a stream of events that holds the answer. To the rest of robotou it is a
//! [`Plugin`] like one run as a program.
//!
//! The server's key goes out as `Authorization: Bearer`, to the configured address alone:
//! redirects are not followed, and plain `http` is refused with a key unless it is this machine.
//! Neither the key nor the address's query is logged.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use ureq::http::Uri;

use crate::host::{log_line, open_log, parse, read_line, Incoming, Log, Plugin, MAX_LINE, QUEUE};

/// Gives the server's key; asked again with `true` when the server refused the last one.
pub type Key = Arc<dyn Fn(bool) -> Result<String, String> + Send + Sync>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a tool may take to answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(600);

/// Whether `uri` is on this machine.
fn is_local(uri: &Uri) -> bool {
    let host = uri.host().unwrap_or("").trim_matches(['[', ']']);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Checks an MCP server's address; `with_key` when it is sent a key.
pub fn check_url(url: &str, with_key: bool) -> Result<(), String> {
    let uri: Uri = url.parse().map_err(|_| "url is not an address")?;
    let scheme = uri.scheme_str().unwrap_or("");
    if !matches!(scheme, "http" | "https") || uri.host().is_none_or(str::is_empty) {
        return Err("url must be an https:// (or http://) address".into());
    }
    if uri.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err("url must not hold a user or password: use api_key_file".into());
    }
    if with_key && scheme == "http" && !is_local(&uri) {
        return Err("a key is sent only over https:// (http:// is for this machine)".into());
    }
    Ok(())
}

/// `url` without its query, which may hold a secret.
pub fn shown_url(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or("")
}

/// Why a message was not answered.
struct Failure {
    why: String,
    /// The server has forgotten the session: a new one must be started.
    session_over: bool,
}

impl From<String> for Failure {
    fn from(why: String) -> Failure {
        Failure {
            why,
            session_over: false,
        }
    }
}

struct Server {
    url: String,
    agent: ureq::Agent,
    key: Option<Key>,
    /// `Mcp-Session-Id`, when the server gave one.
    session: Mutex<Option<String>>,
    /// The protocol version the server answered `initialize` with.
    version: Mutex<Option<String>>,
    log: Log,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Plugin {
    /// Talks to the MCP server `name` at `url`, with what happens written to `log`. Nothing is
    /// sent before the first message.
    pub fn connect(name: &str, url: &str, key: Option<Key>, log: &Path) -> Result<Plugin> {
        check_url(url, key.is_some()).map_err(|why| anyhow!(why))?;
        let local = url.parse::<Uri>().is_ok_and(|uri| is_local(&uri));
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(ANSWER_TIMEOUT))
            .timeout_recv_body(Some(ANSWER_TIMEOUT));
        if local {
            config = config.proxy(None);
        }
        let log = open_log(log);
        log_line(&log, &format!("--- started: {}", shown_url(url)));
        let server = Arc::new(Server {
            url: url.to_string(),
            agent: ureq::Agent::new_with_config(config.build()),
            key,
            session: Mutex::default(),
            version: Mutex::default(),
            log: Arc::clone(&log),
        });
        let (tx, incoming) = sync_channel(QUEUE);
        let (outgoing, lines) = sync_channel(QUEUE);
        std::thread::spawn(move || server.run(&lines, &tx));
        Ok(Plugin::from_parts(name, None, outgoing, incoming, log))
    }
}

impl Server {
    /// Sends the messages of `lines` until robotou is done with the server.
    fn run(self: Arc<Self>, lines: &Receiver<String>, tx: &SyncSender<Incoming>) {
        for line in lines {
            let message: Value = serde_json::from_str(&line).unwrap_or_default();
            let method = message.get("method").and_then(Value::as_str);
            let id = method.and_then(|_| message.get("id")?.as_u64());
            match method {
                // Not MCP's: ending the session says it.
                Some("shutdown") => {}
                // Calls answer side by side; the rest in order, `initialize` before all.
                Some(method) if id.is_some() && method != "initialize" => {
                    let (server, tx) = (Arc::clone(&self), tx.clone());
                    std::thread::spawn(move || server.exchange(&line, id, &tx));
                }
                _ => self.exchange(&line, id, tx),
            }
        }
        self.end_session();
    }

    /// Sends one message and hands on what comes back; a call always gets an answer.
    fn exchange(&self, line: &str, id: Option<u64>, tx: &SyncSender<Incoming>) {
        let Err(failure) = self.send(line, id, tx) else {
            return;
        };
        log_line(&self.log, &failure.why);
        if let Some(id) = id {
            let _ = tx.send(Incoming::Response {
                id,
                result: Err(failure.why),
            });
        }
        if failure.session_over {
            let _ = tx.send(Incoming::Exited { code: None });
        }
    }

    fn post(
        &self,
        line: &str,
        refresh_key: bool,
    ) -> Result<ureq::http::Response<ureq::Body>, String> {
        let mut request = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if let Some(session) = lock(&self.session).as_deref() {
            request = request.header("Mcp-Session-Id", session);
        }
        if let Some(version) = lock(&self.version).as_deref() {
            request = request.header("MCP-Protocol-Version", version);
        }
        if let Some(key) = &self.key {
            request = request.header("Authorization", format!("Bearer {}", key(refresh_key)?));
        }
        request
            .send(line.trim_end())
            .map_err(|e| format!("cannot reach {}: {e}", shown_url(&self.url)))
    }

    fn send(&self, line: &str, id: Option<u64>, tx: &SyncSender<Incoming>) -> Result<(), Failure> {
        let mut response = self.post(line, false)?;
        if response.status() == 401 && self.key.is_some() {
            // It may have been changed since it was read.
            response = self.post(line, true)?;
        }
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let kind = header("content-type").unwrap_or_default();
        let new_session = header("mcp-session-id");
        let location = header("location");
        let mut body = BufReader::new(response.into_body().into_reader());
        if !(200..300).contains(&status) {
            let had_session = lock(&self.session).is_some();
            if status == 404 && had_session {
                *lock(&self.session) = None;
                return Err(Failure {
                    why: "the server ended the session; the next call starts another".into(),
                    session_over: true,
                });
            }
            return Err(refusal(status, location.as_deref(), self.key.is_some(), body).into());
        }
        if new_session.is_some() {
            *lock(&self.session) = new_session;
        }
        // Nothing comes back for a notification or an answer.
        let Some(id) = id else { return Ok(()) };
        let answered = if kind.starts_with("text/event-stream") {
            self.read_events(&mut body, id, tx)
        } else {
            let mut text = String::new();
            body.take(MAX_LINE as u64)
                .read_to_string(&mut text)
                .map_err(|e| format!("the answer broke off: {e}"))?;
            self.hand_on(&text, id, tx)
        };
        if answered {
            Ok(())
        } else {
            Err("the server ended its reply without an answer"
                .to_string()
                .into())
        }
    }

    /// Hands on the messages of an event stream until the answer to `id`; whether it came.
    fn read_events(&self, body: &mut impl BufRead, id: u64, tx: &SyncSender<Incoming>) -> bool {
        let mut data = String::new();
        loop {
            let line = read_line(body);
            match line.as_deref() {
                Some("") | None => {
                    if !data.is_empty() && self.hand_on(&data, id, tx) {
                        return true;
                    }
                    data.clear();
                    if line.is_none() {
                        return false;
                    }
                }
                Some(line) => {
                    if let Some(part) = line.strip_prefix("data:") {
                        if data.len() + part.len() > MAX_LINE {
                            return false;
                        }
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(part.strip_prefix(' ').unwrap_or(part));
                    }
                }
            }
        }
    }

    /// Hands on the message in `text`; whether it is the answer to `id`.
    fn hand_on(&self, text: &str, id: u64, tx: &SyncSender<Incoming>) -> bool {
        let Some(message) = parse(text) else {
            log_line(&self.log, &format!("(not a message) {text}"));
            return false;
        };
        let answer = match &message {
            Incoming::Response { id: of, result } if *of == id => {
                // Only `initialize` answers with it.
                if let Some(version) = result
                    .as_ref()
                    .ok()
                    .and_then(|r| r.get("protocolVersion")?.as_str())
                {
                    *lock(&self.version) = Some(version.to_string());
                }
                true
            }
            _ => false,
        };
        tx.send(message).is_err() || answer
    }

    /// Tells the server that the session is not used any more.
    fn end_session(&self) {
        let Some(session) = lock(&self.session).take() else {
            return;
        };
        let mut request = self
            .agent
            .delete(&self.url)
            .header("Mcp-Session-Id", session);
        if let Some(Ok(key)) = self.key.as_ref().map(|key| key(false)) {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let _ = request.call();
    }
}

/// What to tell the user of an answer that is not a success.
fn refusal(status: u16, location: Option<&str>, with_key: bool, body: impl Read) -> String {
    match status {
        300..=399 => format!(
            "the server sends on to {} (HTTP {status}), which is not followed: set url to it if \
             you trust it",
            shown_url(location.unwrap_or("another address"))
        ),
        401 | 403 if with_key => format!("the server refused the key (HTTP {status})"),
        401 => "the server wants a key (HTTP 401): set api_key_file, api_key_command or \
                api_key_env; signing in with a browser is not supported"
            .into(),
        _ => {
            let mut text = String::new();
            let _ = body.take(4096).read_to_string(&mut text);
            let said = serde_json::from_str::<Value>(&text)
                .unwrap_or(json!(null))
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map_or(text.trim().to_string(), str::to_string);
            let said: String = said.chars().take(300).collect();
            format!("the server answered HTTP {status}: {said}")
        }
    }
}

/// An HTTP server for tests, here and in robotou.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use serde_json::Value;

    /// A request as it came: `head` is its first line and headers, in lowercase.
    #[derive(Debug, Clone)]
    pub struct Request {
        pub head: String,
        pub body: Value,
    }

    /// Serves each request with what `answer` gives: the status, further header lines (each
    /// ended by `\r\n`) and the body. Returns the address and the requests so far.
    pub fn serve(
        answer: impl Fn(&Request) -> (u16, String, String) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<Request>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (requests, answer) = (Arc::clone(&seen), Arc::new(answer));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (requests, answer) = (Arc::clone(&requests), Arc::clone(&answer));
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        if reader.read_line(&mut head).unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let length = head
                        .to_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let request = Request {
                        head: head.to_lowercase(),
                        body: serde_json::from_slice(&body).unwrap_or_default(),
                    };
                    requests.lock().unwrap().push(request.clone());
                    let (status, headers, text) = answer(&request);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                });
            }
        });
        (url, seen)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{serve, Request};
    use super::*;
    use crate::host::tests::next;
    use std::time::Instant;

    const JSON: &str = "Content-Type: application/json\r\n";

    fn answer(request: &Request, result: Value) -> String {
        json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result}).to_string()
    }

    fn connect(url: &str, key: Option<Key>) -> (Plugin, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let plugin = Plugin::connect("web", url, key, &dir.path().join("log")).unwrap();
        (plugin, dir)
    }

    fn key(text: &'static str) -> Option<Key> {
        Some(Arc::new(move |_| Ok(text.to_string())))
    }

    fn error_of(message: Incoming) -> String {
        match message {
            Incoming::Response { result: Err(e), .. } => e,
            other => panic!("not an error: {other:?}"),
        }
    }

    #[test]
    fn a_session_is_started_used_and_ended() {
        let (url, seen) = serve(|r| match r.body["method"].as_str() {
            Some("initialize") => (
                200,
                format!("{JSON}Mcp-Session-Id: s-1\r\n"),
                answer(r, json!({"protocolVersion": "2025-03-26"})),
            ),
            // A stream: a comment, the server's own request, then the answer on two lines.
            Some("tools/list") => {
                let text = answer(r, json!({"tools": []})).replacen(',', ",\ndata: ", 1);
                let ping = json!({"jsonrpc": "2.0", "id": "p", "method": "ping"});
                let text =
                    format!(": hi\n\nevent: message\ndata: {ping}\n\nid: 4\ndata: {text}\n\n");
                (200, "Content-Type: text/event-stream\r\n".into(), text)
            }
            _ => (202, String::new(), String::new()),
        });
        let (mut plugin, dir) = connect(&format!("{url}?secret=q"), key("k-1"));
        let id = plugin.call("initialize", json!({})).unwrap();
        assert!(
            matches!(next(&mut plugin), Incoming::Response { id: of, result: Ok(_) } if of == id)
        );
        plugin
            .notify("notifications/initialized", json!({}))
            .unwrap();
        let id = plugin.call("tools/list", json!({})).unwrap();
        assert!(matches!(next(&mut plugin), Incoming::Request { method, .. } if method == "ping"));
        assert_eq!(
            next(&mut plugin),
            Incoming::Response {
                id,
                result: Ok(json!({"tools": []}))
            }
        );
        plugin.respond(json!("p"), Ok(json!({}))).unwrap();
        plugin.stop(Duration::ZERO);
        let until = Instant::now() + Duration::from_secs(10);
        while seen.lock().unwrap().len() < 5 {
            assert!(Instant::now() < until, "{:?}", seen.lock().unwrap());
            std::thread::sleep(Duration::from_millis(5));
        }
        let seen = seen.lock().unwrap();
        assert!(!seen[0].head.contains("mcp-session-id"));
        for request in &seen[1..] {
            assert!(request.head.contains("mcp-session-id: s-1"), "{request:?}");
            assert!(request.head.contains("authorization: bearer k-1"));
        }
        assert!(seen[1].head.contains("mcp-protocol-version: 2025-03-26"));
        assert_eq!(seen[1].body["method"], "notifications/initialized");
        assert_eq!(seen[3].body["id"], "p");
        assert!(seen[4].head.starts_with("delete "));
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(log.contains("/mcp") && !log.contains("secret") && !log.contains("k-1"));
    }

    #[test]
    fn a_session_the_server_forgot_ends_it() {
        let (url, _) = serve(|r| match r.body["method"].as_str() {
            Some("initialize") => (
                200,
                format!("{JSON}Mcp-Session-Id: s\r\n"),
                answer(r, json!({})),
            ),
            _ => (404, String::new(), String::new()),
        });
        let (mut plugin, _dir) = connect(&url, None);
        plugin.call("initialize", json!({})).unwrap();
        next(&mut plugin);
        plugin.call("tools/call", json!({})).unwrap();
        assert!(error_of(next(&mut plugin)).contains("ended the session"));
        assert_eq!(next(&mut plugin), Incoming::Exited { code: None });
    }

    #[test]
    fn a_refused_key_is_read_again_once() {
        let (url, seen) = serve(|r| {
            if r.head.contains("bearer new") {
                (200, JSON.into(), answer(r, json!({})))
            } else {
                (401, String::new(), String::new())
            }
        });
        let changed: Key = Arc::new(|again| Ok(if again { "new" } else { "old" }.to_string()));
        let (mut plugin, _dir) = connect(&url, Some(changed));
        plugin.call("initialize", json!({})).unwrap();
        assert!(matches!(
            next(&mut plugin),
            Incoming::Response { result: Ok(_), .. }
        ));
        let (mut plugin, _dir) = connect(&url, key("wrong"));
        plugin.call("initialize", json!({})).unwrap();
        assert!(error_of(next(&mut plugin)).contains("refused the key"));
        let (mut plugin, _dir) = connect(&url, None);
        plugin.call("initialize", json!({})).unwrap();
        assert!(error_of(next(&mut plugin)).contains("wants a key"));
        assert_eq!(seen.lock().unwrap().len(), 5);
    }

    #[test]
    fn a_redirect_is_not_followed() {
        let (other, reached) = serve(|_| (200, String::new(), String::new()));
        let (url, _) = serve(move |_| (307, format!("Location: {other}\r\n"), String::new()));
        let (mut plugin, _dir) = connect(&url, key("k"));
        plugin.call("initialize", json!({})).unwrap();
        assert!(error_of(next(&mut plugin)).contains("not followed"));
        assert!(reached.lock().unwrap().is_empty());
    }

    #[test]
    fn failures_answer_the_call() {
        let (url, _) = serve(|r| match r.body["method"].as_str() {
            Some("empty") => (
                200,
                "Content-Type: text/event-stream\r\n".into(),
                ": x\n\n".into(),
            ),
            _ => (
                500,
                JSON.into(),
                r#"{"error": {"message": "out of order"}}"#.into(),
            ),
        });
        let (mut plugin, _dir) = connect(&url, None);
        plugin.call("empty", json!({})).unwrap();
        assert!(error_of(next(&mut plugin)).contains("without an answer"));
        plugin.call("other", json!({})).unwrap();
        assert!(error_of(next(&mut plugin)).contains("HTTP 500: out of order"));
        // Nothing listens there.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (mut plugin, _dir) = connect(&format!("http://{port}/"), None);
        plugin.call("initialize", json!({})).unwrap();
        assert!(error_of(next(&mut plugin)).contains("cannot reach"));
    }

    /// `ROBOTOU_TEST_MCP_URL` names a server without a key, such as the one `npx -y
    /// @modelcontextprotocol/server-everything streamableHttp` runs on port 3001 (`/mcp`).
    #[test]
    #[ignore = "needs ROBOTOU_TEST_MCP_URL and an MCP server there"]
    fn a_real_server_lists_its_tools() {
        let url = std::env::var("ROBOTOU_TEST_MCP_URL").expect("ROBOTOU_TEST_MCP_URL");
        let (mut plugin, dir) = connect(&url, None);
        let mut ask = |method: &str, params: Value| {
            let id = plugin.call(method, params).unwrap();
            loop {
                match next(&mut plugin) {
                    Incoming::Response { id: of, result } if of == id => break result.unwrap(),
                    Incoming::Exited { .. } => panic!("it ended"),
                    _ => {}
                }
            }
        };
        ask(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "robotou-test", "version": "0"}}),
        );
        let listed = ask("tools/list", json!({}));
        let tools = listed["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        eprintln!("{names:?}");
        assert!(!names.is_empty());
        if names.contains(&"get-sum") {
            let sum = json!({"name": "get-sum", "arguments": {"a": 19, "b": 23}});
            let said = ask("tools/call", sum).to_string();
            eprintln!("{said}");
            assert!(said.contains("42"), "{said}");
        }
        plugin.stop(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(500));
        eprintln!(
            "{}",
            std::fs::read_to_string(dir.path().join("log")).unwrap()
        );
    }

    #[test]
    fn addresses_are_checked() {
        for url in [
            "https://example.com/mcp",
            "http://127.0.0.1:80/",
            "http://[::1]:1/",
            "http://localhost/",
        ] {
            assert_eq!(check_url(url, true), Ok(()), "{url}");
        }
        assert_eq!(check_url("http://example.com/", false), Ok(()));
        assert!(check_url("http://example.com/", true).is_err());
        assert!(check_url("http://localhost.example.com/", true).is_err());
        for url in [
            "",
            "example.com",
            "ftp://example.com/",
            "https://me:pw@example.com/",
        ] {
            assert!(check_url(url, false).is_err(), "{url}");
        }
    }
}
