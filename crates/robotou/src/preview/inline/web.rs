//! Render only an explicitly selected HTTP(S) URL in a fresh browser profile.
//! No saved browser profile, terminal output or file path is used as a URL.
mod live;
use super::{App, Source, Viewer};
use robotou_core::t;
use std::any::Any;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use url::Url;
use zeroize::Zeroizing;

fn parse(input: &str) -> Result<Url, String> {
    let invalid = || t!("Use web preview with an HTTP or HTTPS URL without credentials.");
    if input.len() > 8192 || input.chars().any(char::is_control) {
        return Err(invalid());
    }
    let url = Url::parse(input).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid());
    }
    Ok(url)
}

impl App {
    pub(crate) fn preview_page(&mut self, args: &[String]) -> Result<(), String> {
        let input = match args {
            [] => {
                let id = self.browser_pane_id();
                (self.panes[&id].as_ref() as &dyn Any)
                    .downcast_ref::<robotou_browser::BrowserPane>()
                    .map(|p| p.current_url())
                    .unwrap_or_default()
            }
            [url] => url.clone(),
            _ => {
                return Err(t!(
                    "Use web preview with an HTTP or HTTPS URL without credentials."
                ))
            }
        };
        let url = parse(&input)?;
        let name = url.origin().ascii_serialization();
        self.inline_image = Some(Box::new(Viewer::new(
            Source::Web(Box::new(Page::new(url))),
            name,
            self.workspace_generation,
        )?));
        Ok(())
    }
}

pub(super) enum Action {
    Click(u32, u32),
    Fill(Zeroizing<String>, String),
    Back,
    Refresh,
}
#[derive(Clone)]
pub(super) struct Info {
    pub origin: String,
    pub clipped: bool,
    pub editable: bool,
    pub interactive: bool,
}
pub(super) struct Page {
    url: Url,
    browser: Option<live::Browser>,
    pub info: Option<Info>,
}
impl Page {
    fn new(url: Url) -> Self {
        Self {
            url,
            browser: None,
            info: None,
        }
    }

    pub(super) fn capture(
        &mut self,
        action: Option<Action>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, String> {
        let budget = live::Budget::new(cancel);
        let failed = || t!("Cannot capture this page. Check the browser and URL, then press F5.");
        if action.is_none() {
            self.browser = None;
            self.info = None;
            let (binary, firefox) = crate::web_local::snapshot_browser().ok_or_else(|| {
                t!("Install Chromium or Firefox, or set ROBOTOU_WEB_BROWSER to its executable.")
            })?;
            self.browser = live::Browser::start(&binary, firefox, &budget).ok();
            if self.browser.is_none() && !cancel() {
                let png = snapshot(&self.url, cancel, &binary, firefox)?;
                self.info = Some(Info {
                    origin: self.url.origin().ascii_serialization(),
                    clipped: false,
                    editable: false,
                    interactive: false,
                });
                return Ok(png);
            }
        }
        let browser = self.browser.as_mut().ok_or_else(failed)?;
        let (png, info) = browser
            .capture(&self.url, action, &budget)
            .map_err(|_| failed())?;
        self.info = Some(info);
        Ok(png)
    }
}

fn snapshot(
    url: &Url,
    cancel: &dyn Fn() -> bool,
    binary: &str,
    firefox: bool,
) -> Result<Vec<u8>, String> {
    let failed = || t!("Cannot capture this page. Check the browser and URL, then press F5.");
    let dir = tempfile::tempdir().map_err(|_| failed())?;
    let profile = dir.path().join("profile");
    std::fs::create_dir(&profile).map_err(|_| failed())?;
    let output = dir.path().join("page.png");
    let mut cmd = Command::new(binary);
    if firefox {
        cmd.args(["--headless", "--no-remote", "--new-instance", "--profile"])
            .arg(&profile)
            .args(["--window-size", "1440,2400", "--screenshot"])
            .arg(&output);
    } else {
        cmd.args([
            "--headless",
            "--no-first-run",
            "--disable-background-networking",
            "--disable-extensions",
            "--no-default-browser-check",
            "--window-size=1440,2400",
            "--hide-scrollbars",
            "--force-device-scale-factor=1",
        ])
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(format!("--screenshot={}", output.display()));
    }
    if cancel() {
        return Err(String::new());
    }
    let mut child = cmd
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| failed())?;
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(failed()),
            Ok(None) if !cancel() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(30))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(t!("Page capture timed out. Press F5 to retry."));
            }
        }
    }
    const MAX: u64 = 24 << 20;
    let mut data = Vec::new();
    std::fs::File::open(output)
        .and_then(|f| f.take(MAX + 1).read_to_end(&mut data))
        .map_err(|_| failed())?;
    if data.len() as u64 > MAX || !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(failed());
    }
    Ok(data)
}

impl Viewer {
    pub(super) fn interactive(&self) -> Option<&Info> {
        self.ready
            .as_ref()?
            .page
            .as_ref()
            .filter(|page| page.interactive)
    }
    pub(super) fn act(&mut self, action: Action) {
        self.revision = self.revision.wrapping_add(1);
        self.ready = None;
        self.requested = None;
        self.drag = None;
        self.action = Some(action);
        self.submit();
    }
    pub(crate) fn paste(&mut self, text: &str) {
        if let Some(edit) = self.editing.as_mut() {
            for c in text.chars().filter(|c| !c.is_control() || *c == '\n') {
                if edit.len() + c.len_utf8() > 8192 {
                    break;
                }
                edit.push(c);
            }
        }
    }
    pub(super) fn edit_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::{KeyCode, KeyModifiers};
        match key.code {
            KeyCode::Esc => self.editing = None,
            KeyCode::Enter => {
                if let Some(text) = self.editing.take() {
                    if self.interactive().is_some_and(|p| p.editable) {
                        self.act(Action::Fill(text, self.name.clone()));
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(edit) = self.editing.as_mut() {
                    edit.pop();
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.paste(c.encode_utf8(&mut [0; 4]))
            }
            _ => {}
        }
    }
    pub(super) fn click(&mut self, col: u16, row: u16) {
        if self.interactive().is_none() || self.requested.is_none_or(|req| req.view != self.view) {
            return;
        }
        let Some(r) = &self.ready else {
            return;
        };
        if r.id != self.current.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let s = r.shape;
        let (cw, ch) = if r.cells.is_some() {
            (1, 2)
        } else {
            self.display.cell
        };
        let axis = |cell: u16, start: u16, available: u16, px: u32, unit: u16| {
            let unit = u32::from(unit).max(1);
            let offset = start + available.checked_sub(px.div_ceil(unit) as u16)? / 2;
            let pos = u32::from(cell.checked_sub(offset)?) * unit;
            (pos < px).then(|| (pos + unit / 2).min(px - 1))
        };
        let body = self.body();
        let (Some(x), Some(y)) = (
            axis(col, body.x, body.width, s.size.0, cw),
            axis(row, body.y, body.height, s.size.1, ch),
        ) else {
            return;
        };
        let (x, y) = if self.view.zoom == 0 {
            let fit = |p: u32, src: u32, out: u32| ((2 * p + 1) * src) / (2 * out);
            (fit(x, s.source.0, s.size.0), fit(y, s.source.1, s.size.1))
        } else {
            s.source_pixel(x, y)
        };
        self.act(Action::Click(x, y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_web_addresses_are_rendered() {
        for url in [
            "file:///tmp/page.html",
            "about:blank",
            "data:text/html,test",
            "--screenshot=x",
            "https://name:password@example.com/",
            "https://example.org/\nfoo",
            "javascript:alert(1)",
        ] {
            assert!(parse(url).is_err());
        }
        assert_eq!(
            parse("https://example.org/a?b=1&c=2#test")
                .unwrap()
                .as_str(),
            "https://example.org/a?b=1&c=2#test"
        );
        assert!(parse("http://localhost:8000/").is_ok());
    }
    #[test]
    fn web_preview_uses_the_image_viewer_and_closes_without_loading() {
        let mut app = App::new_default();
        assert!(app
            .execute("browser.preview", vec!["file:///example".into()])
            .is_err());
        assert!(app.inline_image.is_none());
        app.run_cmdline("web preview https://example.org/private?value=1");
        assert_eq!(
            app.inline_image.as_ref().unwrap().name,
            "https://example.org"
        );
        app.handle_key(crossterm::event::KeyCode::Esc.into());
        assert!(app.inline_image.is_none());
    }
    #[test]
    fn web_actions_distinguish_drags_and_never_replay_input() {
        use super::super::{Display, Protocol, Ready, Request};
        use crossterm::event::{KeyCode, MouseButton::Left, MouseEvent, MouseEventKind as Kind};
        let mut app = App::new_default();
        app.run_cmdline("web preview https://example.org/");
        let v = app.inline_image.as_mut().unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        v.tx = tx;
        v.screen = ratatui::layout::Rect::new(0, 0, 80, 32);
        v.display = Display {
            protocol: Protocol::Kitty,
            cell: (8, 16),
        };
        v.view = robotou_server::pixels::View {
            width: 640,
            height: 480,
            zoom: 1500,
            center: Some((600, 3000)),
        };
        v.requested = Some(Request {
            view: v.view,
            display: v.display,
            revision: 0,
        });
        v.ready = Some(Ready {
            id: 0,
            shape: v.view.shape((1280, 4200)).unwrap(),
            cells: None,
            data: "".into(),
            page: Some(Info {
                origin: v.name.clone(),
                interactive: true,
                clipped: false,
                editable: true,
            }),
        });
        let mouse = |kind| MouseEvent {
            kind,
            column: 40,
            row: 16,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        v.mouse(mouse(Kind::Down(Left)));
        v.mouse(mouse(Kind::Drag(Left)));
        v.mouse(mouse(Kind::Up(Left)));
        assert!(rx.try_recv().is_err());
        v.key(KeyCode::F(2).into());
        v.paste("中文");
        assert!(!v.key(KeyCode::Char('q').into()));
        assert_eq!(v.editing.as_ref().unwrap().as_str(), "中文q");
        assert!(!v.key(KeyCode::Esc.into()));
        assert!(v.editing.is_none());
        assert!(rx.try_recv().is_err());
        v.mouse(mouse(Kind::Down(Left)));
        v.mouse(mouse(Kind::Up(Left)));
        let (_, _, Some(Action::Click(x, y))) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!((x, y), (603, 3005));
        v.requested = None;
        v.submit();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    #[ignore = "requires a local headless browser and loopback sockets"]
    fn web_preview_real_browser() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().take(10).flatten() {
                let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0; 2048];
                let _ = socket.read(&mut buf);
                let _=socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n");
                let page = if buf.starts_with(b"GET /next ") {
                    r#"<!doctype html><style>body{background:#010203}</style>"#
                } else {
                    r#"<!doctype html><style>body{background:#5df46b;margin:0;height:4200px}
                    input,a{position:absolute;left:20px;width:300px;height:70px}</style>
                    <input style="top:3200px" oninput="if(this.value===&quot;中文'q&quot;)document.body.style.background='rgb(10,20,30)'">
                    <a href="/next" style="top:3500px">Next</a>"#
                };
                let _ = socket.write_all(page.as_bytes());
            }
        });
        let mut page = Page::new(url.clone());
        let frame = |page: &mut Page, action| {
            let png = page.capture(action, &|| false).unwrap();
            assert!(page.info.as_ref().unwrap().interactive);
            robotou_server::pixels::decode(&png).unwrap()
        };
        let img = frame(&mut page, None);
        assert_eq!(img.height(), 4200);
        assert_eq!(img[(720, 4100)].0, [93, 244, 107]);
        frame(&mut page, Some(Action::Click(140, 3230)));
        assert!(page.info.as_ref().unwrap().editable);
        let img = frame(
            &mut page,
            Some(Action::Fill(
                Zeroizing::new("中文'q".into()),
                url.origin().ascii_serialization(),
            )),
        );
        assert_eq!(img[(720, 4100)].0, [10, 20, 30]);
        let img = frame(&mut page, Some(Action::Click(110, 3530)));
        assert_eq!(img[(720, 600)].0, [1, 2, 3]);
        assert_eq!(frame(&mut page, Some(Action::Back)).height(), 4200);
    }
}
