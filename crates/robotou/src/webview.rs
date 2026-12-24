//! Untrusted document previews run in disposable processes. Only the bundled
//! Markdown editor can attach to the desktop window and request buffer saves.
pub(crate) mod editor;
#[cfg(target_os = "linux")]
mod pdf;
#[cfg(any(windows, target_os = "macos"))]
mod portable;
mod snapshot;

use anyhow::{ensure, Context, Result};
#[cfg(target_os = "linux")]
use gtk::prelude::*;
use std::io::Read;
#[cfg(target_os = "linux")]
use webkit2gtk::{FileChooserRequestExt, PermissionRequestExt, SettingsExt, WebViewExt};
#[cfg(target_os = "linux")]
use wry::WebViewExtUnix;
use wry::{NewWindowResponse, WebViewBuilder};

const MAX_PIXELS: usize = 16_000_000;

pub(crate) fn render(args: &[String]) -> Result<()> {
    let [kind, width, height, page] = args else {
        anyhow::bail!("invalid renderer request")
    };
    let (width, height, page) = (
        width.parse::<u32>()?,
        height.parse::<u32>()?,
        page.parse::<u32>()?,
    );
    ensure!((1..=4096).contains(&width) && (1..=4096).contains(&height) && page > 0);
    if kind == "html-live" {
        let mut len = [0; 4];
        std::io::stdin().read_exact(&mut len)?;
        let size = u32::from_le_bytes(len);
        ensure!(u64::from(size) <= crate::preview::FILE_LIMIT && page == 1);
        let mut bytes = vec![0; size as usize];
        std::io::stdin().read_exact(&mut bytes)?;
        return snapshot::run(
            &String::from_utf8_lossy(&bytes),
            width,
            height,
            page,
            true,
            true,
        );
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(crate::preview::FILE_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= crate::preview::FILE_LIMIT);
    match kind.as_str() {
        "html" | "html-js" => snapshot::run(
            &String::from_utf8_lossy(&bytes),
            width,
            height,
            page,
            kind == "html-js",
            false,
        ),
        #[cfg(target_os = "linux")]
        "pdf" => pdf::render(bytes, width, page),
        #[cfg(any(windows, target_os = "macos"))]
        "pdf" => portable::pdf(bytes, width, page),
        _ => anyhow::bail!("unknown document type"),
    }
}

// No workspace reader or IPC bridge is installed for previews.
// The trusted, bundled editor alone adds a message handler before build_gtk.
fn builder<'a>(builder: WebViewBuilder<'a>) -> WebViewBuilder<'a> {
    builder
        .with_incognito(true)
        .with_clipboard(false)
        .with_devtools(false)
        .with_permission_handler(|_| wry::PermissionResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
}

#[cfg(target_os = "linux")]
fn configure(wry: &wry::WebView, scripts: bool) -> Result<webkit2gtk::WebView> {
    let web = wry.webview();
    let settings = WebViewExt::settings(&web).context("WebKit settings")?;
    settings.set_enable_javascript(scripts);
    settings.set_enable_javascript_markup(scripts);
    settings.set_enable_page_cache(false);
    settings.set_enable_dns_prefetching(false);
    settings.set_allow_file_access_from_file_urls(false);
    settings.set_allow_universal_access_from_file_urls(false);
    settings.set_javascript_can_access_clipboard(false);
    settings.set_javascript_can_open_windows_automatically(false);
    settings.set_enable_html5_local_storage(false);
    settings.set_enable_webrtc(false);
    settings.set_enable_media_stream(false);
    settings.set_enable_media(false);
    settings.set_enable_webaudio(false);
    settings.set_enable_webgl(false);
    settings.set_hardware_acceleration_policy(webkit2gtk::HardwareAccelerationPolicy::Never);
    web.connect_permission_request(|_, request| {
        request.deny();
        true
    });
    web.connect_run_file_chooser(|_, request| {
        request.cancel();
        true
    });
    web.connect_script_dialog(|_, _| true);
    web.connect_context_menu(|_, _, _, _| true);
    Ok(web)
}
