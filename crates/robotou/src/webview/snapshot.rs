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

#[cfg(any(windows, target_os = "macos"))]
pub(super) fn run(source: &str, width: u32, height: u32, page: u32, scripts: bool) -> Result<()> {
    super::portable::preview(document(source, scripts), width, height, page)
}

#[cfg(target_os = "linux")]
pub(super) fn run(source: &str, width: u32, height: u32, page: u32, scripts: bool) -> Result<()> {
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
    web.set_zoom_level(1.0 / f64::from(scale));
    let done = Rc::new(Cell::new(false));
    let success = done.clone();
    let started = Cell::new(false);
    web.connect_load_changed(move |web, event| {
        if event != LoadEvent::Finished || started.replace(true) {
            return;
        }
        let web = web.clone();
        let success = success.clone();
        let delay = if scripts { 150 } else { 0 };
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            let script = measure(width, page);
            let settings = WebViewExt::settings(&web).unwrap();
            // Measurement uses a separate script world. Markup stays disabled
            // for mail, Markdown, memos and scriptless HTML.
            settings.set_enable_javascript(true);
            let target = web.clone();
            web.evaluate_javascript(
                &script,
                Some("robotou-measure"),
                None,
                gio::Cancellable::NONE,
                move |result| {
                    settings.set_enable_javascript(false);
                    let Ok(value) = result else {
                        gtk::main_quit();
                        return;
                    };
                    let metrics = value.to_str();
                    target.snapshot(
                        SnapshotRegion::FullDocument,
                        SnapshotOptions::NONE,
                        gio::Cancellable::NONE,
                        move |result| {
                            if let Ok(surface) = result {
                                success.set(emit(surface, &metrics, width as usize).is_ok());
                            }
                            gtk::main_quit();
                        },
                    );
                },
            );
        });
    });
    window.show_all();
    wry.load_html(&document(source, scripts))?;
    glib::timeout_add_seconds_local_once(20, gtk::main_quit);
    gtk::main();
    ensure!(done.get(), "WebKit did not produce a snapshot");
    Ok(())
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
    let (mut links, positions, pages): (Vec<serde_json::Value>, Vec<(String, u32)>, u32) =
        serde_json::from_str(metrics)?;
    let mut anchors: BTreeMap<_, _> = positions
        .into_iter()
        .take(256)
        .filter(|(name, _)| name.len() <= 384)
        .collect();
    links.truncate(256);
    links.retain(|l| l["href"].as_str().is_some_and(|s| s.len() <= 384));
    loop {
        let header = serde_json::to_vec(
            &json!({"width":width,"height":height,"pages":pages,"links":links,"anchors":anchors}),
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
