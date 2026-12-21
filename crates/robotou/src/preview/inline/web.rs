//! Render only an explicitly selected HTTP(S) URL in a fresh browser profile.
//! No saved browser profile, terminal output or file path is used as a URL.
use super::{App, Source, Viewer};
use robotou_core::t;
use std::any::Any;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use url::Url;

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
            Source::Web(url),
            name,
            self.workspace_generation,
        )?));
        Ok(())
    }
}

pub(super) fn capture(url: &Url, cancel: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
    let (binary, firefox) = crate::web_local::snapshot_browser().ok_or_else(|| {
        t!("Install Chromium or Firefox, or set ROBOTOU_WEB_BROWSER to its executable.")
    })?;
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
    #[ignore = "requires a local headless browser and loopback sockets"]
    fn web_preview_real_browser() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().take(4).flatten() {
                let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0; 2048];
                let _ = socket.read(&mut buf);
                let page = concat!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n",
                    "<!doctype html><style>body{background:#5df46b}</style>"
                );
                let _ = socket.write_all(page.as_bytes());
            }
        });
        let png = capture(&url, &|| false).unwrap();
        let img = robotou_server::pixels::decode(&png).unwrap();
        assert_eq!(img.dimensions(), (1440, 2400));
        assert_eq!(img[(720, 1200)].0, [93, 244, 107]);
    }
}
