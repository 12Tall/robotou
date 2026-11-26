//! The system clipboard for panes that copy text (the SQL grid, the browser's URL copy). The
//! editor keeps its own in-memory fallback; this helper only reports whether the system took it.

/// Puts `text` on the system clipboard. The error says why it could not (no display, SSH, CI).
pub fn set_text(text: &str) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text.to_string()))
        .map_err(|err| err.to_string())
}

/// The text on the system clipboard, `None` when it holds no text or cannot be read.
pub fn get_text() -> Option<String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .ok()
        .filter(|text| !text.is_empty())
}
