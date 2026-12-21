//! A single page in a disposable browser profile. Only speak to a loopback
//! port reported in that profile, never to an existing desktop browser.
use super::{parse, Action, Info};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    io::ErrorKind,
    net::{Ipv4Addr, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};
use url::Url;

type Result<T> = std::result::Result<T, ()>;

struct Process {
    child: Child,
    profile: tempfile::TempDir,
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn endpoint(path: &Path, firefox: bool) -> Option<(u16, String)> {
    if firefox {
        let contents = std::fs::read(path.join("WebDriverBiDiServer.json")).ok()?;
        let v: Value = serde_json::from_slice(&contents).ok()?;
        if v["ws_host"] != "127.0.0.1" {
            return None;
        }
        Some((v["ws_port"].as_u64()?.try_into().ok()?, "/session".into()))
    } else {
        let contents = std::fs::read_to_string(path.join("DevToolsActivePort")).ok()?;
        let mut lines = contents.lines();
        let port = lines.next()?.parse().ok()?;
        let id = lines.next()?.strip_prefix("/devtools/browser/")?;
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return None;
        }
        Some((port, format!("/devtools/browser/{id}")))
    }
}

pub(super) struct Browser {
    socket: WebSocket<TcpStream>,
    _process: Process,
    next: u64,
    firefox: bool,
    context: String,
}

pub(super) struct Budget<'a> {
    cancel: &'a dyn Fn() -> bool,
    deadline: Instant,
}
impl<'a> Budget<'a> {
    pub(super) fn new(cancel: &'a dyn Fn() -> bool) -> Self {
        Self {
            cancel,
            deadline: Instant::now() + Duration::from_secs(25),
        }
    }
    fn check(&self) -> Result<()> {
        if (self.cancel)() || Instant::now() >= self.deadline {
            Err(())
        } else {
            Ok(())
        }
    }
    fn wait(&self) -> Result<()> {
        self.check()?;
        std::thread::sleep(Duration::from_millis(40));
        Ok(())
    }
}

impl Browser {
    pub(super) fn start(binary: &str, firefox: bool, budget: &Budget) -> Result<Self> {
        budget.check()?;
        let profile = tempfile::tempdir().map_err(|_| ())?;
        let mut cmd = Command::new(binary);
        if firefox {
            cmd.args(["--headless", "--no-remote", "--new-instance", "--profile"])
                .arg(profile.path());
        } else {
            cmd.args([
                "--headless",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-extensions",
                "--disable-background-networking",
                "--hide-scrollbars",
            ])
            .arg(format!("--user-data-dir={}", profile.path().display()));
        }
        let child = cmd
            .args(["--remote-debugging-port=0", "about:blank"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| ())?;
        let mut process = Process { child, profile };
        let start = Instant::now();
        let (port, path) = loop {
            if let Some(ep) = endpoint(process.profile.path(), firefox) {
                break ep;
            }
            if process.child.try_wait().map_err(|_| ())?.is_some()
                || start.elapsed() > Duration::from_secs(6)
            {
                return Err(());
            }
            budget.wait()?;
        };
        let stream =
            TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(1))
                .map_err(|_| ())?;
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .map_err(|_| ())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(1)))
            .map_err(|_| ())?;
        let limits = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(33 << 20))
            .max_frame_size(Some(33 << 20));
        let (socket, _) = tungstenite::client::client_with_config(
            format!("ws://127.0.0.1:{port}{path}"),
            stream,
            Some(limits),
        )
        .map_err(|_| ())?;
        let mut browser = Self {
            socket,
            _process: process,
            next: 0,
            firefox,
            context: String::new(),
        };
        if firefox {
            browser.call("session.new", json!({"capabilities":{}}), budget)?;
            let tree = browser.call("browsingContext.getTree", json!({}), budget)?;
            browser.context = tree["contexts"][0]["context"].as_str().ok_or(())?.into();
            browser.call(
                "browsingContext.setViewport",
                json!({"context":browser.context,"viewport":{"width":1280,"height":800},"devicePixelRatio":1}),
                budget,
            )?;
        } else {
            // A full Chrome build can stall on the first navigation in the
            // default profile. Keep this preview in its own disposable context.
            let context = browser.call(
                "Target.createBrowserContext",
                json!({"disposeOnDetach": true}),
                budget,
            )?;
            let context_id = context["browserContextId"].as_str().ok_or(())?;
            let page = browser.call(
                "Target.createTarget",
                json!({"url": "about:blank", "browserContextId": context_id}),
                budget,
            )?;
            let attached = browser.call(
                "Target.attachToTarget",
                json!({"targetId":page["targetId"],"flatten":true}),
                budget,
            )?;
            browser.context = attached["sessionId"].as_str().ok_or(())?.into();
            browser.call(
                "Emulation.setDeviceMetricsOverride",
                json!({"width":1280,"height":800,"deviceScaleFactor":1,"mobile":false}),
                budget,
            )?;
        }
        Ok(browser)
    }

    fn call(&mut self, method: &str, params: Value, budget: &Budget) -> Result<Value> {
        budget.check()?;
        self.next += 1;
        let mut request = json!({"id":self.next,"method":method,"params":params});
        if !self.firefox && !self.context.is_empty() {
            request["sessionId"] = json!(self.context);
        }
        self.socket
            .send(Message::text(request.to_string()))
            .map_err(|_| ())?;
        loop {
            budget.check()?;
            let msg = match self.socket.read() {
                Ok(Message::Text(text)) => text,
                Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue
                }
                _ => return Err(()),
            };
            let mut value: Value = serde_json::from_str(&msg).map_err(|_| ())?;
            if value["id"] == self.next {
                if value.get("error").is_some() || value.get("result").is_none() {
                    return Err(());
                }
                return Ok(value["result"].take());
            }
        }
    }

    fn evaluate(&mut self, expression: &str, budget: &Budget) -> Result<Value> {
        let mut response = if self.firefox {
            self.call(
                "script.evaluate",
                json!({"expression":expression,"target":{"context":self.context},"awaitPromise":false}),
                budget,
            )?
        } else {
            self.call(
                "Runtime.evaluate",
                json!({"expression":expression,"returnByValue":true}),
                budget,
            )?
        };
        if response.get("exceptionDetails").is_some() || response["type"] == "exception" {
            return Err(());
        }
        Ok(response["result"]["value"].take())
    }

    fn navigate(&mut self, url: &Url, budget: &Budget) -> Result<()> {
        if self.firefox {
            self.call(
                "browsingContext.navigate",
                json!({"context":self.context,"url":url.as_str(),"wait":"complete"}),
                budget,
            )?;
        } else {
            let result = self.call("Page.navigate", json!({"url":url.as_str()}), budget)?;
            if result.get("errorText").is_some() {
                return Err(());
            }
        }
        Ok(())
    }

    pub(super) fn capture(
        &mut self,
        url: &Url,
        action: Option<Action>,
        budget: &Budget,
    ) -> Result<(Vec<u8>, Info)> {
        match action {
            None => self.navigate(url, budget)?,
            Some(Action::Click(x, y)) => {
                let script = include_str!("click.js")
                    .replace("POINT_X", &x.to_string())
                    .replace("POINT_Y", &y.to_string());
                self.evaluate(&script, budget)?;
            }
            Some(Action::Fill(text, origin)) => {
                let script = format!(
                    "({})({},{})",
                    include_str!("fill.js"),
                    json!(text.as_str()),
                    json!(origin)
                );
                if self.evaluate(&script, budget)? != true {
                    return Err(());
                }
            }
            Some(Action::Back) => {
                self.evaluate("history.back()", budget)?;
            }
            Some(Action::Refresh) => {}
        }
        // Navigation triggered by a click may replace the execution context.
        // Retry only the read, never replay a click or edit.
        for _ in 0..4 {
            budget.wait()?;
        }
        let metrics = loop {
            if let Ok(Value::String(data)) = self.evaluate(include_str!("metrics.js"), budget) {
                break serde_json::from_str::<Metrics>(&data).map_err(|_| ())?;
            }
            budget.wait()?;
        };
        let origin = parse(&metrics.url)
            .map_err(|_| ())?
            .origin()
            .ascii_serialization();
        let width = metrics.width.clamp(1, 8192);
        let height = metrics.height.clamp(1, (24_000_000 / width).min(24000));
        let result = if self.firefox {
            self.call(
                "browsingContext.captureScreenshot",
                json!({"context":self.context,"origin":"document",
                    "clip":{"type":"box","x":0,"y":0,"width":width,"height":height}}),
                budget,
            )?
        } else {
            self.call(
                "Page.captureScreenshot",
                json!({"format":"png","captureBeyondViewport":true,
                    "clip":{"x":0,"y":0,"width":width,"height":height,"scale":1}}),
                budget,
            )?
        };
        let encoded = result["data"].as_str().ok_or(())?;
        if encoded.len() > 32 << 20 {
            return Err(());
        }
        let png = STANDARD.decode(encoded).map_err(|_| ())?;
        Ok((
            png,
            Info {
                origin,
                editable: metrics.editable,
                clipped: width < metrics.width || height < metrics.height,
                interactive: true,
            },
        ))
    }
}

#[derive(serde::Deserialize)]
struct Metrics {
    url: String,
    width: u32,
    height: u32,
    editable: bool,
}
