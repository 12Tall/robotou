use super::*;
#[cfg(target_os = "linux")]
use gtk::{cairo, gio, glib};
#[cfg(target_os = "linux")]
use javascriptcore::ValueExt;
use serde_json::json;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::{cell::Cell, rc::Rc, time::Duration};
use std::{collections::BTreeMap, io::Write};
#[cfg(target_os = "linux")]
use webkit2gtk::{LoadEvent, SnapshotOptions, SnapshotRegion};
#[cfg(target_os = "linux")]
use wry::WebViewBuilderExtUnix;

fn document(source: &str, scripts: bool) -> String {
    let script = if scripts {
        "'unsafe-inline' data:"
    } else {
        "'none'"
    };
    let source = source.replace('\0', "");
    format!(
        r#"<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy"
        content="default-src 'none'; script-src {script}; style-src 'unsafe-inline' data:; img-src data:;
        font-src data:; base-uri 'none'; form-action 'none'; connect-src 'none'; media-src 'none';
        object-src 'none'; frame-src 'none'; worker-src 'none'; manifest-src 'none'; child-src 'none'">
        <style>:where(img){{max-width:100%;height:auto}} :where(pre){{white-space:pre-wrap;overflow-wrap:anywhere}}</style>{source}"#
    )
}

pub(super) fn measure(width: u32, page: u32) -> String {
    include_str!("../preview/measure.js")
        .replace("STRIDE", &(15_000_000 / width).min(10_000).to_string())
        .replace("PAGE_NUMBER", &page.to_string())
}

// Only the application writes this pipe. No JS IPC handler or file server is
// registered. The page only sees DOM events, never a reference to the host.
pub(super) fn read_inputs(mut deliver: impl FnMut(Option<String>) -> bool + Send + 'static) {
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut input = std::io::stdin().lock();
        loop {
            let mut line = String::new();
            if input.by_ref().take(65536).read_line(&mut line).is_err() || !line.ends_with('\n') {
                break;
            }
            let Ok(events) = serde_json::from_str::<Vec<serde_json::Value>>(&line) else {
                break;
            };
            if events.len() > 32 || !deliver(Some(serde_json::to_string(&events).unwrap())) {
                break;
            }
        }
        deliver(None);
    });
}

pub(super) fn live_script(events: &str) -> String {
    format!("({})({events})", include_str!("live.js"))
}

#[cfg(any(windows, target_os = "macos"))]
pub(super) fn run(
    source: &str,
    width: u32,
    height: u32,
    page: u32,
    scripts: bool,
    live: bool,
) -> Result<()> {
    super::portable::preview(document(source, scripts), width, height, page, live)
}

#[cfg(target_os = "linux")]
pub(super) fn run(
    source: &str,
    width: u32,
    height: u32,
    page: u32,
    scripts: bool,
    live: bool,
) -> Result<()> {
    gtk::init()?;
    let window = gtk::OffscreenWindow::new();
    let stride = (15_000_000 / width).min(10_000);
    // Winit supplies physical pixels. Wayland GTK may ignore GDK_SCALE, so
    // cancel the compositor scale in both viewport size and WebKit zoom.
    let scale = window.scale_factor().max(1) as u32;
    window.set_default_size(
        width.max(64).div_ceil(scale) as i32,
        height.max(64).min(stride).div_ceil(scale) as i32,
    );
    let wry = builder(WebViewBuilder::new())
        .with_navigation_handler(|url| url == "about:blank")
        .build_gtk(&window)?;
    let web = configure(&wry, scripts)?;
    if live {
        // Keep the isolated world alive across WebKit evaluations so pointer
        // capture and the mutation observer survive separate input frames.
        use webkit2gtk::{
            UserContentInjectedFrames, UserContentManagerExt, UserScript, UserScriptInjectionTime,
        };
        web.user_content_manager()
            .context("missing content manager")?
            .add_script(&UserScript::for_world(
                "globalThis.__robotouPreviewState = {dirty:true};",
                UserContentInjectedFrames::TopFrame,
                UserScriptInjectionTime::Start,
                "robotou-measure",
                &[],
                &[],
            ));
    }
    web.set_zoom_level(1.0 / f64::from(scale));
    let done = Rc::new(Cell::new(false));
    let started = Cell::new(false);
    let ready = Rc::new(Cell::new(false));
    if live {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        read_inputs(move |event| tx.send(event).is_ok());
        let ready = ready.clone();
        let web = web.clone();
        glib::timeout_add_local(Duration::from_millis(12), move || {
            if ready.get() {
                match rx.try_recv() {
                    Ok(Some(events)) => {
                        ready.set(false);
                        capture(&web, live_script(&events), width, true, ready.clone());
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    _ => {
                        gtk::main_quit();
                        return glib::ControlFlow::Break;
                    }
                }
            }
            glib::ControlFlow::Continue
        });
    }
    let success = done.clone();
    web.connect_load_changed(move |web, event| {
        if event != LoadEvent::Finished || started.replace(true) {
            return;
        }
        let web = web.clone();
        let result = if live { ready.clone() } else { success.clone() };
        let delay = if scripts { 150 } else { 0 };
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            let script = if live {
                live_script("[]")
            } else {
                measure(width, page)
            };
            capture(&web, script, width, live, result);
        });
    });
    window.show_all();
    wry.load_html(&document(source, scripts))?;
    if !live {
        glib::timeout_add_seconds_local_once(20, gtk::main_quit);
    }
    gtk::main();
    ensure!(live || done.get(), "WebKit did not produce a snapshot");
    Ok(())
}

#[cfg(target_os = "linux")]
fn capture(
    web: &webkit2gtk::WebView,
    script: String,
    width: u32,
    live: bool,
    ready: Rc<Cell<bool>>,
) {
    let settings = WebViewExt::settings(web).unwrap();
    // Measurement and input run in an isolated world. Static previews
    // continue to have page JavaScript disabled.
    settings.set_enable_javascript(true);
    let target = web.clone();
    web.evaluate_javascript(
        &script,
        Some("robotou-measure"),
        None,
        gio::Cancellable::NONE,
        move |result| {
            if !live {
                settings.set_enable_javascript(false);
            }
            let Ok(value) = result else {
                gtk::main_quit();
                return;
            };
            let metrics = value.to_str();
            if live && metrics.is_empty() {
                if io::stdout()
                    .write_all(b"\n")
                    .and_then(|_| io::stdout().flush())
                    .is_err()
                {
                    gtk::main_quit();
                }
                ready.set(true);
                return;
            }
            target.snapshot(
                if live {
                    SnapshotRegion::Visible
                } else {
                    SnapshotRegion::FullDocument
                },
                SnapshotOptions::TRANSPARENT_BACKGROUND,
                gio::Cancellable::NONE,
                move |result| {
                    let ok =
                        result.is_ok_and(|surface| emit(surface, &metrics, width as usize).is_ok());
                    ready.set(ok);
                    if !live || !ok {
                        gtk::main_quit();
                    }
                },
            );
        },
    );
}

#[cfg(target_os = "linux")]
fn emit(surface: cairo::Surface, metrics: &str, viewport: usize) -> Result<()> {
    let image = cairo::ImageSurface::try_from(surface)
        .map_err(|_| anyhow::anyhow!("expected image surface"))?;
    let (width, height, stride) = (
        image.width() as usize,
        image.height() as usize,
        image.stride() as usize,
    );
    ensure!(width > 0 && height > 0 && width.checked_mul(height).is_some_and(|n| n <= MAX_PIXELS));
    ensure!(
        matches!(image.format(), cairo::Format::ARgb32 | cairo::Format::Rgb24)
            && stride >= width * 4
    );
    // The last logical GTK pixel can straddle an odd-width pane on HiDPI.
    let width = width.min(viewport);
    let mut out = io::BufWriter::new(io::stdout().lock());
    write_header(&mut out, metrics, width, height)?;
    let opaque = image.format() == cairo::Format::Rgb24;
    let mut status = Ok(());
    let mut row = vec![0u8; width * 4];
    image.with_data(|bytes| {
        for line in bytes.chunks_exact(stride).take(height) {
            row.copy_from_slice(&line[..width * 4]);
            for px in row.as_chunks_mut::<4>().0 {
                #[cfg(target_endian = "little")]
                px.swap(0, 2);
                #[cfg(target_endian = "big")]
                px.rotate_left(1);
                if opaque {
                    px[3] = 255;
                } else if (1..255).contains(&px[3]) {
                    // Cairo supplies premultiplied ARGB. The raster compositor
                    // expects straight RGBA, including antialiased glyph edges.
                    let alpha = u16::from(px[3]);
                    for channel in &mut px[..3] {
                        *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
                    }
                }
            }
            if let Err(e) = out.write_all(&row) {
                status = Err(e);
                break;
            }
        }
    })?;
    status?;
    out.flush()?;
    Ok(())
}

pub(super) fn write_header(
    out: &mut impl Write,
    metrics: &str,
    width: usize,
    height: usize,
) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Metrics(
        Vec<serde_json::Value>,
        Vec<(String, u32)>,
        u32,
        #[serde(default)] Option<String>,
    );
    let Metrics(mut links, positions, pages, resume) = serde_json::from_str(metrics)?;
    let resume = resume.filter(|s| s.len() <= 8192);
    let mut anchors: BTreeMap<_, _> = positions
        .into_iter()
        .take(256)
        .filter(|(name, _)| name.len() <= 384)
        .collect();
    links.truncate(256);
    links.retain(|l| l["href"].as_str().is_some_and(|s| s.len() <= 8192));
    loop {
        let header = serde_json::to_vec(
            &json!({"width":width,"height":height,"pages":pages,"links":links,"anchors":anchors,"resume":resume}),
        )?;
        if header.len() < 256 * 1024 {
            out.write_all(&header)?;
            out.write_all(b"\n")?;
            break;
        }
        if !anchors.is_empty() {
            anchors.clear()
        } else {
            links.truncate(links.len() / 2)
        }
    }
    Ok(())
}
