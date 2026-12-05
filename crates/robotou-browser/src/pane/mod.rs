//! The browser pane: page tabs over a text-mode browser. Pages load on worker threads and are
//! polled from `tick`; the layout is redone from the stored body when the width changes, without
//! fetching again. Keys live in `keys`, mouse in `mouse`, drawing in `draw`.

mod draw;
mod keys;
mod mouse;
mod octants;
mod page;
mod pixels;
pub use pixels::Graphics;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyEvent, KeyEventKind, MouseEvent};
use ratatui::layout::Rect;
use robotou_core::t;
use robotou_core::{Ctx, Handled, MenuItem, PageLoad, PageSnapshot, Pane, PaneEvent, PaneKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::about;
use crate::address::{classify, search_url, Target, DEFAULT_SEARCH_URL};
use crate::fetch::{FetchRequest, Fetcher, Method, Response};
use crate::layout::SpanRef;

pub use page::{layout_raw, Body, HistoryEntry, LineEdit, Load, PageTab, Raw};

/// Entries kept in the history that `about:history` lists.
pub const HISTORY_MAX: usize = 500;

/// Columns scrolled by one `h` / `l` press or Shift+wheel notch.
const HSCROLL_STEP: usize = 4;

/// Width laid out before the first render tells the real one.
const DEFAULT_WIDTH: u16 = 80;

/// Browser settings from `[browser]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Search URL template; `{}` is the query.
    pub search_url: String,
    /// The page a new tab opens.
    pub home: String,
    /// What loads pages: Chromium (scripts run) or the built-in text engine.
    pub engine: crate::chromium::Engine,
    /// The Chromium to use instead of looking for one.
    pub chromium: Option<String>,
    /// How the pixel view shows images.
    pub graphics: pixels::Graphics,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            search_url: DEFAULT_SEARCH_URL.to_string(),
            home: "about:home".to_string(),
            engine: crate::chromium::Engine::Auto,
            chromium: None,
            graphics: pixels::Graphics::Auto,
        }
    }
}

impl Settings {
    /// Validate browser settings without loading a page or starting a fetch worker.
    pub fn with_config(&self, text: &str) -> Result<Self, String> {
        #[derive(Deserialize, Default)]
        struct Browser {
            search_url: Option<String>,
            home: Option<String>,
            engine: Option<String>,
            chromium: Option<String>,
            graphics: Option<String>,
        }
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            browser: Browser,
        }
        let file: File = toml::from_str(text).map_err(|e| format!("[browser]: {e}"))?;
        let mut settings = self.clone();
        if let Some(template) = file.browser.search_url {
            search_url(&template, "x").map_err(|e| format!("[browser] {e}"))?;
            settings.search_url = template;
        }
        if let Some(home) = file.browser.home {
            let url = Url::parse(&home).map_err(|e| t!("[browser] home: {e}", e))?;
            if !matches!(url.scheme(), "http" | "https" | "about") {
                return Err(t!("[browser] home must use http, https or about"));
            }
            settings.home = home;
        }
        if let Some(engine) = file.browser.engine {
            settings.engine = crate::chromium::Engine::parse(&engine).ok_or_else(|| {
                t!(
                    "[browser] engine must be auto, chromium or text, not `{engine}`",
                    engine
                )
            })?;
        }
        if let Some(graphics) = file.browser.graphics {
            settings.graphics = pixels::Graphics::parse(&graphics).ok_or_else(|| {
                format!(
                    "[browser] graphics must be auto, kitty, sixel, iterm2, octants or halfblocks, \
                     not `{graphics}`"
                )
            })?;
        }
        if let Some(path) = file.browser.chromium {
            settings.chromium = Some(path).filter(|p| !p.trim().is_empty());
        }
        Ok(settings)
    }
}

/// One entry of the global history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryItem {
    pub url: String,
    pub title: String,
}

/// Link hint labels: each code is followed by the link or field it names.
pub struct Hints {
    pub codes: Vec<(String, SpanRef)>,
    pub typed: String,
}

/// The saved form of the pane.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedState {
    tabs: Vec<SavedTab>,
    active: usize,
    history: Vec<HistoryItem>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedTab {
    entries: Vec<SavedEntry>,
    pos: usize,
    scroll: usize,
    hscroll: usize,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedEntry {
    url: String,
    scroll: usize,
    title: String,
    post: bool,
}

/// The web tab's pane.
pub struct BrowserPane {
    tabs: Vec<PageTab>,
    active: usize,
    global_history: Vec<HistoryItem>,
    fetcher: Arc<Mutex<Fetcher>>,
    settings: Settings,
    /// The address bar text while the bar has focus.
    address: Option<LineEdit>,
    hints: Option<Hints>,
    /// Digits typed for "go to [n]".
    pending: String,
    strip_offset: usize,
    /// Columns of the tab strip at the last render (the pane minus the `+` button).
    strip_width: usize,
    /// The active tab the strip last scrolled to; the strip follows the active tab only when it
    /// changes, so that the user can scroll it by hand.
    strip_shown: Option<usize>,
    /// Rows of page at the last render.
    page_height: usize,
    /// Columns of the pane at the last render.
    page_width: u16,
    /// The engine and Chromium tab the fetcher uses.
    chromium: crate::chromium::Link,
    /// The page as Chromium draws it, instead of the text layout.
    pixels: Option<pixels::PixelView>,
}

fn about_url(name: &str) -> Url {
    Url::parse(&format!("about:{name}")).expect("about URLs parse")
}

impl Default for BrowserPane {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserPane {
    /// A pane with one tab at the home page, loaded when it is first drawn.
    pub fn new() -> Self {
        Self::from_state(&Value::Null)
    }

    /// A pane rebuilt from its saved state. Every restored tab loads when it is first shown.
    pub fn from_state(state: &Value) -> Self {
        let saved: SavedState = serde_json::from_value(state.clone()).unwrap_or_default();
        let mut tabs: Vec<PageTab> = saved.tabs.iter().filter_map(restore_tab).collect();
        if tabs.is_empty() {
            let mut tab = PageTab::new(about_url("home"));
            tab.stale = true;
            tabs.push(tab);
        }
        let active = saved.active.min(tabs.len() - 1);
        let fetcher = Fetcher::new();
        BrowserPane {
            tabs,
            active,
            global_history: saved.history,
            chromium: fetcher.chromium(),
            fetcher: Arc::new(Mutex::new(fetcher)),
            pixels: None,
            settings: Settings::default(),
            address: None,
            hints: None,
            pending: String::new(),
            strip_offset: 0,
            strip_width: 0,
            strip_shown: None,
            page_height: 0,
            page_width: DEFAULT_WIDTH,
        }
    }

    /// Applies `[browser]` from the text of `config.toml`. An invalid value is an error and the
    /// settings stay as they were.
    pub fn configure(&mut self, config_toml: &str) -> Result<(), String> {
        self.settings = self.settings.with_config(config_toml)?;
        self.chromium
            .configure(self.settings.engine, self.settings.chromium.clone());
        Ok(())
    }

    /// Switches between the text view and the pixel view, where the page shows as Chromium
    /// draws it and takes clicks and keys. Returns what to tell the user: why the pixel view
    /// cannot open, that the text view is back, or (entering the pixel view) how to make it
    /// sharper, when there is a way. (While it is open, the pane's status says so.)
    pub fn toggle_pixels(&mut self) -> Option<String> {
        match self.try_toggle_pixels() {
            Err(message) => Some(message),
            Ok(()) => self
                .pixels
                .as_ref()
                .and_then(|view| view.sharper())
                .map(str::to_string),
        }
    }

    fn try_toggle_pixels(&mut self) -> Result<(), String> {
        if self.pixels.is_some() {
            self.leave_pixels();
            return Err("text view".into());
        }
        let url = self.active_tab().current().url.clone();
        if !matches!(url.scheme(), "http" | "https") {
            return Err(t!("the pixel view shows web pages: open one first"));
        }
        let page = match self.chromium.page() {
            Ok(Some(page)) => page,
            Ok(None) => {
                return Err(match self.chromium.unavailable() {
                    Some(why) => t!("the pixel view needs Chromium: {why}", why),
                    None => t!("the pixel view needs Chromium: [browser] engine is text"),
                })
            }
            Err(why) => return Err(t!("the pixel view needs Chromium: {why}", why)),
        };
        // The tab may show a page loaded before Chromium was used: show it there too.
        if page.url().as_ref() != Some(&url) {
            let page = Arc::clone(&page);
            std::thread::spawn(move || {
                let _ = page.load(&FetchRequest::get(url));
            });
        }
        self.pixels = Some(pixels::PixelView::new(page, self.settings.graphics));
        Ok(())
    }

    /// Back to the text view, at the page the pixel view ended on.
    fn leave_pixels(&mut self) {
        let Some(view) = self.pixels.take() else {
            return;
        };
        let current = self.active_tab().current().url.clone();
        match view.page().url() {
            Some(url) if url != current => self.navigate(FetchRequest::get(url)),
            // Scripts may have changed the page without navigating: read it again.
            _ => self.reload(),
        }
    }

    /// Whether the pixel view is on.
    pub fn pixel_view(&self) -> bool {
        self.pixels.is_some()
    }

    /// The settings in use.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The URL of the active tab's current entry.
    pub fn current_url(&self) -> String {
        self.active_tab().current().url.to_string()
    }

    /// The page tabs, in strip order.
    pub fn tabs(&self) -> &[PageTab] {
        &self.tabs
    }

    /// The active page tab.
    pub fn active_tab(&self) -> &PageTab {
        &self.tabs[self.active]
    }

    /// The active page tab, mutably.
    pub fn active_tab_mut(&mut self) -> &mut PageTab {
        &mut self.tabs[self.active]
    }

    /// Index of the active page tab.
    pub fn active_index(&self) -> usize {
        self.active
    }

    /// The global history, newest first.
    pub fn history(&self) -> &[HistoryItem] {
        &self.global_history
    }

    /// The page the active tab shows, as plain text, once it is loaded.
    pub fn page_text(&self) -> Option<PageSnapshot> {
        let tab = self.active_tab();
        let doc = tab.doc.as_ref()?;
        Some(PageSnapshot {
            title: tab.title(),
            url: tab.current().url.to_string(),
            text: doc.plain_text(),
        })
    }

    /// Shows a page the agent read in a new background tab: it is laid out here and the active
    /// tab stays as it is.
    pub fn open_background_page(&mut self, resp: Response) {
        self.tabs.push(PageTab::new(resp.final_url.clone()));
        let i = self.tabs.len() - 1;
        self.install(i, Raw::from_response(resp), true);
    }

    fn home_url(&self) -> Url {
        Url::parse(&self.settings.home).unwrap_or_else(|_| about_url("home"))
    }

    fn width(&self) -> u16 {
        self.page_width.max(1)
    }

    fn history_pairs(&self) -> Vec<(String, String)> {
        self.global_history
            .iter()
            .map(|h| (h.url.clone(), h.title.clone()))
            .collect()
    }

    /// Navigates the active tab to `req` as a new history entry. A fragment-only change of the
    /// loaded page jumps to the anchor instead of loading again.
    fn navigate(&mut self, mut req: FetchRequest) {
        if req.method == Method::Get {
            if let Some(target) = crate::search::unwrap_redirect(&req.url) {
                req = FetchRequest::get(target);
            }
        }
        let i = self.active;
        let post = req.method != Method::Get;
        if !post && self.jump_to_fragment(i, &req.url) {
            return;
        }
        let tab = &mut self.tabs[i];
        let pos = tab.pos;
        tab.history[pos].scroll = tab.scroll;
        tab.history.truncate(pos + 1);
        tab.history.push(HistoryEntry::new(req.url.clone(), post));
        tab.pos = tab.history.len() - 1;
        tab.scroll = 0;
        tab.hscroll = 0;
        tab.selected = None;
        tab.field_edit = None;
        tab.find = None;
        self.load(i, req);
    }

    /// Same page with a `#fragment`: moves to the anchor and records a history entry. Returns
    /// false when the URL is a different document (or nothing is loaded).
    fn jump_to_fragment(&mut self, i: usize, url: &Url) -> bool {
        let tab = &self.tabs[i];
        let (Some(fragment), Some(doc)) = (url.fragment(), tab.doc.as_ref()) else {
            return false;
        };
        if without_fragment(&tab.current().url) != without_fragment(url) {
            return false;
        }
        let Some(&line) = doc.anchors.get(fragment) else {
            return true;
        };
        let tab = &mut self.tabs[i];
        let pos = tab.pos;
        tab.history[pos].scroll = tab.scroll;
        tab.history.truncate(pos + 1);
        let mut entry = HistoryEntry::new(url.clone(), false);
        entry.title = tab.current().title.clone();
        tab.history.push(entry);
        tab.pos += 1;
        tab.scroll = line;
        tab.selected = None;
        true
    }

    /// Loads `req` into tab `i`: `about:` pages at once, everything else on a worker thread.
    fn load(&mut self, i: usize, req: FetchRequest) {
        if req.url.scheme() == "about" {
            let name = req.url.path().to_string();
            let html = about::page(&name, &self.settings.search_url, &self.history_pairs());
            match html {
                Some(html) => {
                    let raw = Raw {
                        body: Body::Html(html),
                        mime: "text/html".into(),
                        status: 200,
                        truncated: false,
                        url: req.url,
                    };
                    self.install(i, raw, false);
                }
                None => {
                    let tab = &mut self.tabs[i];
                    tab.raw = None;
                    tab.doc = None;
                    tab.load = Load::Error(t!("there is no about:{name} page", name));
                }
            }
            return;
        }
        let (tx, rx) = mpsc::channel();
        let fetcher = Arc::clone(&self.fetcher);
        let host = req.url.host_str().unwrap_or(req.url.scheme()).to_string();
        std::thread::spawn(move || {
            let result = match fetcher.lock() {
                Ok(mut fetcher) => fetcher.fetch(req).map_err(|e| format!("{e:#}")),
                Err(_) => Err(t!("the fetcher stopped after an earlier panic")),
            };
            let _ = tx.send(result);
        });
        let tab = &mut self.tabs[i];
        tab.raw = None;
        tab.doc = None;
        tab.stale = false;
        tab.load = Load::Loading {
            rx,
            started: Instant::now(),
            host,
        };
    }

    /// Makes `raw` the body of tab `i`: lays it out, keeps it for POST entries and titles the
    /// entry. `record` adds the page to the global history.
    fn install(&mut self, i: usize, raw: Raw, record: bool) {
        let width = self.width();
        let doc = layout_raw(&raw, width);
        let title = if doc.title.trim().is_empty() {
            page::default_title(&raw.url)
        } else {
            doc.title.trim().to_string()
        };
        let url = raw.url.clone();
        let tab = &mut self.tabs[i];
        tab.load = Load::Idle;
        if tab.current().post {
            tab.current_mut().cache = Some(raw.clone());
        }
        tab.current_mut().title = title.clone();
        tab.doc_width = width;
        tab.doc = Some(doc);
        tab.raw = Some(raw);
        if record && url.scheme() != "about" {
            self.remember(url, title);
        }
    }

    /// Lays every loaded tab out again when the pane width changed. The body is not fetched again.
    fn ensure_layout(&mut self) {
        let width = self.page_width;
        for tab in &mut self.tabs {
            let PageTab {
                raw,
                doc,
                doc_width,
                find,
                ..
            } = tab;
            let (Some(raw), true) = (raw.as_ref(), *doc_width != width) else {
                continue;
            };
            let mut new = layout_raw(raw, width);
            if let Some(old) = doc.as_ref() {
                page::carry_field_state(old, &mut new);
            }
            *doc = Some(new);
            *doc_width = width;
            if let Some(find) = find.as_mut() {
                keys::refresh_matches(find, doc.as_ref());
            }
        }
    }

    fn remember(&mut self, url: Url, title: String) {
        let text = url.to_string();
        self.global_history.retain(|h| h.url != text);
        self.global_history
            .insert(0, HistoryItem { url: text, title });
        self.global_history.truncate(HISTORY_MAX);
    }

    /// Loads a tab that was restored from a session (or the current entry of a tab that has no
    /// body): from its cache for a POST result, otherwise by fetching its URL.
    fn load_current(&mut self, i: usize) {
        let tab = &mut self.tabs[i];
        tab.stale = false;
        let (url, cache, scroll) = {
            let entry = tab.current();
            (entry.url.clone(), entry.cache.clone(), entry.scroll)
        };
        tab.scroll = scroll;
        match cache {
            Some(raw) => self.install(i, raw, false),
            None => {
                self.tabs[i].current_mut().post = false;
                self.load(i, FetchRequest::get(url));
            }
        }
    }

    fn ensure_loaded(&mut self, i: usize) {
        if self.tabs.get(i).is_some_and(|t| t.stale) {
            self.load_current(i);
        }
    }

    /// Moves the active tab `delta` entries in its history.
    fn go(&mut self, delta: isize, ctx: &mut Ctx) {
        let i = self.active;
        let tab = &mut self.tabs[i];
        let target = tab.pos as isize + delta;
        if target < 0 || target as usize >= tab.history.len() {
            ctx.notify(if delta < 0 {
                t!("no earlier page in this tab")
            } else {
                t!("no later page in this tab")
            });
            return;
        }
        let pos = tab.pos;
        tab.history[pos].scroll = tab.scroll;
        tab.pos = target as usize;
        let entry = tab.history[tab.pos].clone();
        tab.scroll = entry.scroll;
        tab.hscroll = 0;
        tab.selected = None;
        tab.field_edit = None;
        tab.find = None;
        match entry.cache {
            Some(raw) => self.install(i, raw, false),
            None => self.load(i, FetchRequest::get(entry.url)),
        }
    }

    /// Fetches the current entry again. A POST result is fetched with GET: its form data is not
    /// kept.
    fn reload(&mut self) {
        let i = self.active;
        let entry = self.tabs[i].current_mut();
        entry.post = false;
        entry.cache = None;
        let url = entry.url.clone();
        self.load(i, FetchRequest::get(url));
    }

    /// Opens `url` in a new tab. A background tab loads but does not take focus.
    fn open_tab(&mut self, url: Url, background: bool) {
        let url = crate::search::unwrap_redirect(&url).unwrap_or(url);
        self.tabs.push(PageTab::new(url.clone()));
        let i = self.tabs.len() - 1;
        if !background {
            self.switch_to(i);
        }
        self.load(i, FetchRequest::get(url));
    }

    fn switch_to(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        self.active = i;
        self.strip_shown = None;
        self.address = None;
        self.hints = None;
        self.ensure_loaded(i);
    }

    /// Closes tab `i`. The last tab is reset to the home page instead.
    fn close_tab(&mut self, i: usize) {
        if self.tabs.len() == 1 {
            let home = self.home_url();
            self.tabs[0] = PageTab::new(home.clone());
            self.active = 0;
            self.load(0, FetchRequest::get(home));
            return;
        }
        if i >= self.tabs.len() {
            return;
        }
        self.tabs.remove(i);
        if self.active > i || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.strip_shown = None;
        self.ensure_loaded(self.active);
    }

    /// Follows a link or form action from the active tab.
    fn follow(&mut self, url: Url) {
        self.navigate(FetchRequest::get(url));
    }

    /// Runs `text` from the address bar: a URL, a host, an about page or a search.
    fn navigate_text(&mut self, text: &str, ctx: &mut Ctx) {
        match classify(text, &self.settings.search_url) {
            Ok(Target::Url(url)) => self.navigate(FetchRequest::get(url)),
            Ok(Target::About(name)) => {
                let url = Url::parse(&format!("about:{name}"));
                match url {
                    Ok(url) => self.navigate(FetchRequest::get(url)),
                    Err(_) => ctx.notify(t!("no about page named {name}", name)),
                }
            }
            Err(message) => ctx.notify(message),
        }
    }

    /// Copies the URL of the active tab to the clipboard.
    fn copy_url(&self, ctx: &mut Ctx) {
        let url = self.current_url();
        let copied = robotou_core::clipboard::Clipboard::new().set(&url);
        ctx.notify(format!(
            "{}{}",
            t!("copied {url}", url),
            robotou_core::clipboard::copied_note(copied)
        ));
    }

    /// Writes the body of the active tab to the download folder.
    fn save_body(&self, ctx: &mut Ctx) {
        let Some(raw) = self.active_tab().raw.as_ref() else {
            ctx.notify(t!("nothing loaded to save"));
            return;
        };
        let dir = download_dir();
        let path = unique_path(&dir, &file_name(&raw.url, &raw.mime));
        let bytes = raw.bytes();
        let result = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &bytes));
        match result {
            Ok(()) => ctx.notify(t!(
                "saved {path} ({kb} KB)",
                path = path.display(),
                kb = (bytes.len() + 512) / 1024
            )),
            Err(err) => ctx.notify(t!("save failed: {err}", err)),
        }
    }

    /// Advances every loading tab; returns true when something changed or is still loading.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        for i in 0..self.tabs.len() {
            let result = match &self.tabs[i].load {
                Load::Loading { rx, .. } => match rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(TryRecvError::Empty) => {
                        changed = true;
                        None
                    }
                    Err(TryRecvError::Disconnected) => Some(Err(t!("the download thread stopped"))),
                },
                _ => None,
            };
            let Some(result) = result else { continue };
            changed = true;
            match result {
                Ok(resp) => self.install(i, Raw::from_response(resp), true),
                Err(message) => {
                    let tab = &mut self.tabs[i];
                    tab.raw = None;
                    tab.doc = None;
                    tab.load = Load::Error(message);
                }
            }
        }
        changed
    }

    /// Switches tabs by `step`, wrapping around.
    fn step_tab(&mut self, step: i32) {
        let count = self.tabs.len() as i32;
        let next = (self.active as i32 + step).rem_euclid(count);
        self.switch_to(next as usize);
    }

    /// Runs a `browser.*` command. Returns false for an unknown id.
    fn command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        match id {
            "browser.open" => {
                let text = args.join(" ");
                self.navigate_text(&text, ctx);
            }
            "browser.search" => {
                let query = args.join(" ");
                if query.trim().is_empty() {
                    ctx.notify(t!("usage: web <query>"));
                } else {
                    match search_url(&self.settings.search_url, &query) {
                        Ok(url) => self.navigate(FetchRequest::get(url)),
                        Err(message) => ctx.notify(message),
                    }
                }
            }
            "browser.new_tab" => {
                let url = match args.first().filter(|a| !a.trim().is_empty()) {
                    Some(_) => match classify(&args.join(" "), &self.settings.search_url) {
                        Ok(Target::Url(url)) => url,
                        Ok(Target::About(name)) => about_url(&name),
                        Err(message) => {
                            ctx.notify(message);
                            return true;
                        }
                    },
                    None => self.home_url(),
                };
                self.open_tab(url, false);
            }
            "browser.back" => self.go(-1, ctx),
            "browser.forward" => self.go(1, ctx),
            "browser.reload" => self.reload(),
            "browser.pixels" => {
                if let Some(message) = self.toggle_pixels() {
                    ctx.notify(message);
                }
            }
            "browser.zoom" => {
                let step = match args.first().map(String::as_str) {
                    Some("in" | "+") => 1,
                    Some("out" | "-") => -1,
                    _ => 0,
                };
                match self.pixels.as_mut() {
                    Some(view) => ctx.notify(view.zoom(step)),
                    None => ctx.notify(t!("zoom is for the pixel view: Alt+P")),
                }
            }
            "browser.home" => {
                let home = self.home_url();
                self.navigate(FetchRequest::get(home));
            }
            "browser.focus_address" => self.focus_address(),
            "browser.send_page" => ctx.run("agent.prefill", vec!["@page ".to_string()]),
            "browser.copy_url" => self.copy_url(ctx),
            "browser.configure" => {
                if let Err(message) = self.configure(args.first().map_or("", String::as_str)) {
                    ctx.notify(message);
                }
            }
            _ => return false,
        }
        true
    }

    /// Focuses the address bar with the current URL, cursor at the end.
    fn focus_address(&mut self) {
        self.address = Some(LineEdit::with_text(&self.current_url()));
        self.hints = None;
    }
}

/// URL with its fragment removed, for "same document" checks.
fn without_fragment(url: &Url) -> Url {
    let mut url = url.clone();
    url.set_fragment(None);
    url
}

/// A tab from its saved form; `None` when it has no valid entry.
fn restore_tab(saved: &SavedTab) -> Option<PageTab> {
    let entries: Vec<HistoryEntry> = saved
        .entries
        .iter()
        .filter_map(|e| {
            let url = Url::parse(&e.url).ok()?;
            Some(HistoryEntry {
                url,
                scroll: e.scroll,
                title: e.title.clone(),
                post: e.post,
                cache: None,
            })
        })
        .collect();
    let first = entries.first()?.url.clone();
    let mut tab = PageTab::new(first);
    tab.pos = saved.pos.min(entries.len() - 1);
    tab.history = entries;
    tab.scroll = saved.scroll;
    tab.hscroll = saved.hscroll;
    tab.stale = true;
    Some(tab)
}

/// The search URL template of the `[browser]` section of a config text; the default when the
/// text has none or it is invalid.
pub fn search_template(config_toml: &str) -> String {
    Settings::default()
        .with_config(config_toml)
        .unwrap_or_default()
        .search_url
}

/// The folder `s` saves into: the user's Downloads folder, else robotou's data folder.
pub fn download_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|dirs| dirs.download_dir().map(Path::to_path_buf))
        .or_else(|| robotou_core::config::data_dir().map(|dir| dir.join("downloads")))
        .unwrap_or_else(|| std::env::temp_dir().join("robotou-downloads"))
}

/// A file name for the body of `url`: its last path segment, or a generic one.
fn file_name(url: &Url, mime: &str) -> String {
    let last = url
        .path_segments()
        .and_then(|mut segments| segments.rfind(|s| !s.is_empty()))
        .map(|s| {
            s.chars()
                .map(|c| {
                    if c.is_control() || "\\/:*?\"<>|".contains(c) {
                        '_'
                    } else {
                        c
                    }
                })
                .collect::<String>()
        })
        .filter(|s| !s.is_empty() && s != "." && s != "..");
    last.unwrap_or_else(|| {
        let ext = match mime {
            "text/html" => "html",
            "text/plain" => "txt",
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "application/pdf" => "pdf",
            _ => "bin",
        };
        format!("page.{ext}")
    })
}

/// `dir/name`, or `dir/stem (n).ext` when that exists already.
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
        _ => (name.to_string(), String::new()),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

impl Pane for BrowserPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Browser
    }

    fn title(&self) -> String {
        "browser".into()
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, focused: bool) {
        draw::render(self, area, buf, focused);
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.kind == KeyEventKind::Release {
            return Handled::No;
        }
        keys::handle_key(self, key, ctx)
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        mouse::handle(self, ev, ctx)
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        match ev {
            PaneEvent::SubTab(step) => self.step_tab(*step),
            PaneEvent::NewSubTab => self.open_tab(self.home_url(), false),
            PaneEvent::CloseSubTab => self.close_tab(self.active),
            _ => {}
        }
    }

    fn menu(&self) -> Vec<MenuItem> {
        [
            ("c", "new page tab", "browser.new_tab"),
            ("x", "close page tab", "subtab.close"),
            ("b", "back", "browser.back"),
            ("r", "reload", "browser.reload"),
            ("y", "copy URL", "browser.copy_url"),
            ("u", "home", "browser.home"),
            ("i", "send page to agent", "browser.send_page"),
            ("p", "pixel view / text view", "browser.pixels"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.to_string(),
            label: label.to_string(),
            command: command.into(),
        })
        .collect()
    }

    fn hints(&self) -> Vec<(String, String)> {
        if self.pixels.is_some() {
            return [("Alt+P", "text view"), ("Ctrl+L", "address")]
                .into_iter()
                .map(|(key, label)| (key.to_string(), label.to_string()))
                .collect();
        }
        [
            ("Ctrl+L", "address"),
            ("f", "hints"),
            ("Tab", "select"),
            ("Enter", "follow"),
            ("b", "back"),
            ("/", "find"),
            ("t", "new tab"),
            ("Alt+P", "pixels"),
        ]
        .into_iter()
        .map(|(key, label)| (key.to_string(), label.to_string()))
        .collect()
    }

    fn save_state(&self) -> Value {
        let tabs = self
            .tabs
            .iter()
            .map(|tab| SavedTab {
                entries: tab
                    .history
                    .iter()
                    .enumerate()
                    .map(|(n, entry)| SavedEntry {
                        url: entry.url.to_string(),
                        scroll: if n == tab.pos {
                            tab.scroll
                        } else {
                            entry.scroll
                        },
                        title: entry.title.clone(),
                        post: entry.post,
                    })
                    .collect(),
                pos: tab.pos,
                scroll: tab.scroll,
                hscroll: tab.hscroll,
            })
            .collect();
        let saved = SavedState {
            tabs,
            active: self.active,
            history: self.global_history.clone(),
        };
        serde_json::to_value(saved).unwrap_or(Value::Null)
    }

    fn tick(&mut self) -> bool {
        self.poll() | self.pixels.as_mut().is_some_and(|v| v.pump())
    }

    fn tick_ctx(&mut self, _ctx: &mut Ctx) -> bool {
        self.tick()
    }

    fn esc_hint(&self) -> String {
        if self.pixels.is_some() && self.address.is_none() {
            t!("goes to the page")
        } else {
            "cancels".into()
        }
    }

    fn wants_esc(&self) -> bool {
        // In the pixel view, Esc is the page's (closing its dialogs and menus).
        self.pixels.is_some()
            || self.address.is_some()
            || self.hints.is_some()
            || !self.pending.is_empty()
            || self.active_tab().field_edit.is_some()
            || self.active_tab().find.is_some()
    }

    fn status(&self) -> Option<String> {
        draw::status(self)
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        self.command(id, args, ctx)
    }

    fn sub_tab_count(&self) -> usize {
        self.tabs.len()
    }

    fn page(&self) -> Option<PageSnapshot> {
        self.page_text()
    }

    fn show_page_in_background(&mut self, page: PageLoad) -> bool {
        let Ok(url) = Url::parse(&page.url) else {
            return false;
        };
        let response = Response {
            final_url: url,
            status: page.status,
            content_type: page.content_type,
            body: page.body,
            redirects: Vec::new(),
            truncated: page.truncated,
        };
        self.open_background_page(response);
        true
    }
}
