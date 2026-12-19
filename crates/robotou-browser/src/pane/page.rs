//! State of one page tab: its history, the loaded body and its laid-out document, scroll
//! position, the selected link or field, and the find bar. Also the small line editor that the
//! address bar, the find bar and text fields share.

use std::sync::mpsc::Receiver;
use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::t;
use url::Url;

use crate::fetch::{decode, Response};
use crate::layout::{layout, layout_text, Doc, SpanRef};

/// The body of a loaded page, decoded when it is text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Html(String),
    Text(String),
    /// Anything else: kept as bytes for `s` (save to Downloads).
    Binary(Vec<u8>),
}

/// A loaded response: the body and what the layout needs to lay it out again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raw {
    pub body: Body,
    /// The MIME type (without parameters), e.g. `text/html`; `unknown` when the server sent none.
    pub mime: String,
    pub status: u16,
    pub truncated: bool,
    /// URL after redirects: the base of relative links.
    pub url: Url,
}

impl Raw {
    /// Builds the raw page from a fetched response.
    pub fn from_response(resp: Response) -> Raw {
        let mime = resp
            .content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let body = if mime.is_empty() || mime == "text/html" || mime == "application/xhtml+xml" {
            Body::Html(decode(&resp.body, &resp.content_type, true))
        } else if mime.starts_with("text/") {
            Body::Text(decode(&resp.body, &resp.content_type, false))
        } else {
            Body::Binary(resp.body)
        };
        let mime = if mime.is_empty() {
            "unknown".to_string()
        } else {
            mime
        };
        Raw {
            body,
            mime,
            status: resp.status,
            truncated: resp.truncated,
            url: resp.final_url,
        }
    }

    /// The bytes that `s` saves.
    pub fn bytes(&self) -> Vec<u8> {
        match &self.body {
            Body::Html(text) | Body::Text(text) => text.as_bytes().to_vec(),
            Body::Binary(bytes) => bytes.clone(),
        }
    }
}

/// Lays `raw` out for `width` columns.
pub fn layout_raw(raw: &Raw, width: u16) -> Doc {
    match &raw.body {
        Body::Html(text) => layout(text, &raw.url, width),
        Body::Text(text) => layout_text(text, width),
        Body::Binary(bytes) => layout_text(
            &t!(
                "binary content ({mime}, {kb} KB) — press Ctrl+S to save",
                mime = raw.mime,
                kb = (bytes.len() + 512) / 1024
            ),
            width,
        ),
    }
}

/// One entry of a tab's history.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub url: Url,
    /// Scroll line when the entry was left.
    pub scroll: usize,
    pub title: String,
    /// Loaded by a POST: going back shows `cache`, since the request cannot be sent again.
    pub post: bool,
    /// The response of a POST, kept in memory only (not saved in sessions).
    pub cache: Option<Raw>,
}

impl HistoryEntry {
    pub fn new(url: Url, post: bool) -> Self {
        let title = default_title(&url);
        HistoryEntry {
            url,
            scroll: 0,
            title,
            post,
            cache: None,
        }
    }
}

/// The title of a page before its own `<title>` is known: the host, or the URL.
pub fn default_title(url: &Url) -> String {
    match url.host_str() {
        Some(host) if url.scheme() != "about" => host.to_string(),
        _ => url.as_str().to_string(),
    }
}

/// Loading state of a tab.
pub enum Load {
    Idle,
    Loading {
        rx: Receiver<Result<Response, String>>,
        started: Instant,
        host: String,
    },
    Error(String),
}

/// Find-in-page state: the query, whether it is being typed, and the lines that match.
#[derive(Debug, Clone, Default)]
pub struct Find {
    pub query: LineEdit,
    pub editing: bool,
    /// Zero-based line numbers of the matching lines.
    pub matches: Vec<usize>,
    /// Index into `matches` of the match that is shown.
    pub current: usize,
}

/// One page tab.
pub struct PageTab {
    pub history: Vec<HistoryEntry>,
    pub pos: usize,
    /// First visible line of the page.
    pub scroll: usize,
    /// Columns scrolled off the left edge (for wide `pre` lines).
    pub hscroll: usize,
    /// The selected link or field.
    pub selected: Option<SpanRef>,
    /// A text field being edited: its field number and the working text.
    pub field_edit: Option<(usize, LineEdit)>,
    pub(super) dropdown: robotou_core::suggest::SuggestionList,
    pub load: Load,
    pub raw: Option<Raw>,
    pub doc: Option<Doc>,
    pub content: robotou_core::scrollbar::ScrollContent,
    /// The width `doc` was laid out for.
    pub doc_width: u16,
    pub find: Option<Find>,
    /// Restored from a session: loaded when the tab is first shown.
    pub stale: bool,
}

impl PageTab {
    /// A tab with one history entry and nothing loaded yet.
    pub fn new(url: Url) -> Self {
        PageTab {
            history: vec![HistoryEntry::new(url, false)],
            pos: 0,
            scroll: 0,
            hscroll: 0,
            selected: None,
            field_edit: None,
            dropdown: Default::default(),
            load: Load::Idle,
            raw: None,
            doc: None,
            content: robotou_core::scrollbar::ScrollContent::new(),
            doc_width: 0,
            find: None,
            stale: false,
        }
    }

    /// The entry the tab shows.
    pub fn current(&self) -> &HistoryEntry {
        &self.history[self.pos.min(self.history.len() - 1)]
    }

    /// The entry the tab shows, mutably.
    pub fn current_mut(&mut self) -> &mut HistoryEntry {
        let last = self.history.len() - 1;
        &mut self.history[self.pos.min(last)]
    }

    /// The tab's title: the title of its current entry.
    pub fn title(&self) -> String {
        let title = self.current().title.trim();
        if title.is_empty() {
            default_title(&self.current().url)
        } else {
            title.to_string()
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.load, Load::Loading { .. })
    }
}

/// Copies the state the user changed (text, checkboxes, radios, selects) from `old` into `new`,
/// matching fields by number. Used when a page is laid out again at another width.
pub fn carry_field_state(old: &Doc, new: &mut Doc) {
    for field in &mut new.fields {
        let Some(previous) = old.fields.iter().find(|f| f.n == field.n && f.n != 0) else {
            continue;
        };
        field.value.clone_from(&previous.value);
        field.checked = previous.checked;
        field.selected = previous.selected;
    }
}

/// A single-line text editor: the text and the cursor, counted in chars.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEdit {
    pub text: String,
    pub cursor: usize,
}

impl LineEdit {
    /// The text with the cursor at its end.
    pub fn with_text(text: &str) -> Self {
        LineEdit {
            text: text.to_string(),
            cursor: text.chars().count(),
        }
    }

    fn byte_at(&self, char_index: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_index)
            .map_or(self.text.len(), |(i, _)| i)
    }

    pub fn len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn insert(&mut self, c: char) {
        let at = self.byte_at(self.cursor);
        self.text.insert(at, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = self.byte_at(self.cursor - 1);
        let end = self.byte_at(self.cursor);
        self.text.replace_range(start..end, "");
        self.cursor -= 1;
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.len() {
            return;
        }
        let start = self.byte_at(self.cursor);
        let end = self.byte_at(self.cursor + 1);
        self.text.replace_range(start..end, "");
    }

    /// Ctrl+U: removes the text before the cursor.
    pub fn clear_before_cursor(&mut self) {
        let end = self.byte_at(self.cursor);
        self.text.replace_range(..end, "");
        self.cursor = 0;
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.len());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.len();
    }
}

/// Keys that edit a [`LineEdit`]. Returns true when the key was one of them.
pub fn apply_line_key(edit: &mut LineEdit, key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if ctrl => match c {
            'u' => edit.clear_before_cursor(),
            'a' => edit.home(),
            'e' => edit.end(),
            _ => return false,
        },
        KeyCode::Char(c) if !alt => edit.insert(c),
        KeyCode::Backspace => edit.backspace(),
        KeyCode::Delete => edit.delete(),
        KeyCode::Left => edit.left(),
        KeyCode::Right => edit.right(),
        KeyCode::Home => edit.home(),
        KeyCode::End => edit.end(),
        _ => return false,
    }
    true
}
