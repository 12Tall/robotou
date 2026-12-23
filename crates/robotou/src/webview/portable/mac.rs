use super::*;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
use objc2_foundation::{NSDictionary, NSError, NSPoint, NSRect, NSSize};
use objc2_web_kit::WKSnapshotConfiguration;
use wry::WebViewExtMacOS;

pub(super) fn capture(
    web: &WebView,
    width: u32,
    height: u32,
    proxy: EventLoopProxy<Event>,
) -> Result<()> {
    let mtm = MainThreadMarker::new().context("snapshot requires main thread")?;
    let view = web.webview();
    let size = NSSize::new(width.into(), height.into());
    // SAFETY: this view belongs to the hidden helper window on AppKit's
    // main thread. WKWebView copies the block until snapshot completion.
    unsafe {
        view.setFrameSize(size);
        let config = WKSnapshotConfiguration::new(mtm);
        config.setRect(NSRect::new(NSPoint::new(0., 0.), size));
        config.setAfterScreenUpdates(true);
        let callback = block2::RcBlock::new(move |image: *mut NSImage, _: *mut NSError| {
            let data = image
                .as_ref()
                .and_then(|im| im.TIFFRepresentation())
                .and_then(|data| NSBitmapImageRep::imageRepWithData(&data))
                .and_then(|rep| {
                    rep.representationUsingType_properties(
                        NSBitmapImageFileType::PNG,
                        &NSDictionary::new(),
                    )
                })
                .map(|bytes| bytes.to_vec());
            let _ = proxy.send_event(Event::Image(data));
        });
        view.takeSnapshotWithConfiguration_completionHandler(Some(&config), &callback);
    }
    Ok(())
}
