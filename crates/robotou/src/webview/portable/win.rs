use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
use windows::core::{w, HSTRING};
use wry::WebViewExtWindows;

pub(super) fn configure(web: &WebView, editing: bool) -> Result<()> {
    // SAFETY: the WebView2 objects stay on the helper's owning STA thread.
    unsafe {
        let settings = web.webview().Settings()?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetIsWebMessageEnabled(editing)?;
        settings.SetAreDefaultScriptDialogsEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
    }
    Ok(())
}

pub(super) fn capture(
    web: &WebView,
    width: u32,
    height: u32,
    proxy: EventLoopProxy<Event>,
) -> Result<()> {
    // Capture the measured strip, including content below the hidden viewport.
    let params = serde_json::json!({"format":"png","captureBeyondViewport":true,
        "clip":{"x":0,"y":0,"width":width,"height":height,"scale":1}});
    let handler =
        CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |status, result| {
            let image = status
                .ok()
                .and_then(|_| serde_json::from_str::<serde_json::Value>(&result).ok())
                .and_then(|v| STANDARD.decode(v["data"].as_str()?).ok());
            let _ = proxy.send_event(Event::Image(image));
            Ok(())
        }));
    // SAFETY: WebView2 retains the completion handler and copies the parameters.
    unsafe {
        web.webview().CallDevToolsProtocolMethod(
            w!("Page.captureScreenshot"),
            &HSTRING::from(params.to_string()),
            &handler,
        )?;
    }
    Ok(())
}
