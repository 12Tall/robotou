use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use robotou_core::{t, Ctx, Handled, Pane, PaneKind};

use super::{hosts::ReadFile, FILE_LIMIT};
mod live;

const MAX_PIXELS: usize = 16_000_000;
const MAX_HEADER: u64 = 256 * 1024;
const SMALL_PAGE: usize = 4 * 1024 * 1024;
const RESIZE_DELAY: Duration = Duration::from_millis(150);
const WARM_TAB: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Markdown,
    Html,
    ScriptedHtml,
    Pdf,
}

pub(crate) fn is_markdown(path: &Path) -> bool {
    matches!(Kind::for_path(path), Ok(Kind::Markdown))
}
impl Kind {
    fn for_path(path: &Path) -> Result<Self, String> {
        match path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "md" | "markdown" | "mdown" | "mkd" => Ok(Self::Markdown),
            "html" | "htm" | "xhtml" => Ok(Self::Html),
            "pdf" => Ok(Self::Pdf),
            _ => Err(t!("Choose a Markdown, HTML, PDF or image file.")),
        }
    }

    fn argument(self) -> &'static str {
        match self {
            Self::Html | Self::Markdown => "html",
            Self::ScriptedHtml => "html-js",
            Self::Pdf => "pdf",
        }
    }
}

#[derive(serde::Deserialize, Clone)]
struct Link {
    href: String,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    anchor: Option<u32>,
}
impl Picture {
    fn link_at(&self, column: u16, row: u16, top: u32) -> Option<usize> {
        let (cw, ch) = robotou_core::graphics::cell_size()?;
        let x = u32::from(column) * u32::from(cw);
        let y = (u32::from(row) * u32::from(ch)).saturating_add(top);
        self.links
            .iter()
            .enumerate()
            .filter_map(|(index, link)| {
                let w = x
                    .saturating_add(cw.into())
                    .min(link.x.saturating_add(link.w))
                    .saturating_sub(x.max(link.x));
                let h = y
                    .saturating_add(ch.into())
                    .min(link.y.saturating_add(link.h))
                    .saturating_sub(y.max(link.y));
                (w > 0 && h > 0).then_some((index, w * h))
            })
            .max_by_key(|(_, area)| *area)
            .map(|(index, _)| index)
    }
}

struct Picture {
    resume: Option<String>,
    anchors: std::collections::HashMap<String, u32>,
    links: Vec<Link>,
    width: u32,
    height: u32,
    pages: usize,
    rgba: Arc<Vec<u8>>,
}

type RenderRequest = (u32, u32, usize);

#[derive(Default)]
struct ImageCache(std::sync::Mutex<Option<Arc<[u8]>>>);

impl ImageCache {
    // Only snapshot workers wait here. A resize may cancel one while another
    // is waiting to render the same document at its new size.
    fn resolve(
        &self,
        data: Arc<[u8]>,
        stopped: &AtomicBool,
        load: robotou_core::graphics::MailImages,
    ) -> Option<Arc<[u8]>> {
        let mut cache = self.0.lock().ok()?;
        if stopped.load(Ordering::Acquire) {
            return None;
        }
        if cache.is_none() {
            let enriched = load(&data, stopped);
            if stopped.load(Ordering::Acquire) {
                return None;
            }
            *cache = Some(enriched.map(Arc::from).unwrap_or(data));
        }
        cache.clone()
    }
}

struct Snapshot {
    request: RenderRequest,
    rx: Receiver<Result<Picture, String>>,
    cancel: Arc<AtomicBool>,
}

impl Snapshot {
    fn start(
        kind: Kind,
        data: Arc<[u8]>,
        request: RenderRequest,
        images: Option<(Arc<ImageCache>, robotou_core::graphics::MailImages)>,
        events: Option<Receiver<serde_json::Value>>,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&cancel);
        std::thread::spawn(move || {
            if stopped.load(Ordering::Acquire) {
                return;
            }
            let data = if let Some((cache, load)) = images {
                let Some(enriched) = cache.resolve(data, &stopped, load) else {
                    return;
                };
                enriched
            } else {
                data
            };
            if let Some(events) = events {
                if let Err(error) = live::run(data, request, &stopped, events, tx.clone()) {
                    let _ = tx.send(Err(error));
                }
                return;
            }
            let result = rasterize(kind, data, request, &stopped);
            let _ = tx.send(result);
        });
        Self {
            request,
            rx,
            cancel,
        }
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}

// Areas are relative to the pane like mouse events, even in a split layout.
struct Button {
    columns: std::ops::Range<u16>,
    key: KeyCode,
}

pub(crate) struct RichPane {
    memo: bool,
    scripts_disabled: bool,
    title: String,
    path: Option<PathBuf>,
    kind: Kind,
    load: Option<Receiver<Result<Vec<u8>, String>>>,
    data: Option<Arc<[u8]>>,
    snapshot: Option<Snapshot>,
    live: Option<live::Live>,
    live_resume: Option<String>,
    picture: Option<Picture>,
    rendered_request: Option<RenderRequest>,
    resize: Option<(RenderRequest, Instant)>,
    buttons: Vec<Button>,
    selected_link: Option<usize>,
    fragment: Option<String>,
    page_count: usize,
    error: Option<String>,
    page: usize,
    scroll: u32,
    visible_pixels: u32,
    mail_generation: Option<u64>,
    image_cache: Option<Arc<ImageCache>>,
    has_https_images: bool,
    hidden_since: Option<Instant>,
}

impl RichPane {
    fn loading(title: String, path: PathBuf, kind: Kind, read: ReadFile) -> Self {
        let mut pane = Self::empty(title);
        pane.path = Some(path);
        pane.kind = kind;
        pane.load_document(read);
        pane
    }

    fn load_document(&mut self, read: ReadFile) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = read(FILE_LIMIT).map_err(|error| match error.kind() {
                std::io::ErrorKind::FileTooLarge => t!("Rich preview is limited to 16 MiB."),
                _ => t!("Cannot read this file for rich preview."),
            });
            let _ = tx.send(result);
        });
        self.load = Some(rx);
    }

    pub(crate) fn memo(text: &str, root: Option<PathBuf>) -> Self {
        let mut pane = Self::empty(String::new());
        pane.memo = true;
        pane.load_document(super::linked::memo_reader(text, root));
        pane
    }

    pub(crate) fn failed(&self) -> bool {
        self.error.is_some()
    }

    pub(crate) fn has_links(&self) -> bool {
        self.picture.as_ref().is_some_and(|p| !p.links.is_empty())
    }

    pub(crate) fn clear_link(&mut self) {
        self.selected_link = None;
    }

    pub(crate) fn selected_href(&self) -> Option<&str> {
        self.picture
            .as_ref()?
            .links
            .get(self.selected_link?)
            .map(|l| l.href.as_str())
    }

    fn empty(title: String) -> Self {
        Self {
            memo: false,
            scripts_disabled: false,
            title,
            path: None,
            kind: Kind::Html,
            load: None,
            data: None,
            snapshot: None,
            live: None,
            live_resume: None,
            picture: None,
            rendered_request: None,
            resize: None,
            buttons: Vec::new(),
            selected_link: None,
            fragment: None,
            page_count: 0,
            error: None,
            page: 1,
            scroll: 0,
            visible_pixels: 1,
            mail_generation: None,
            image_cache: None,
            has_https_images: false,
            hidden_since: None,
        }
    }

    fn html(title: String, html: String) -> Self {
        let mut pane = Self::empty(title);
        if html.len() as u64 > FILE_LIMIT {
            pane.error = Some(t!("Rich preview is limited to 16 MiB."));
        } else {
            pane.data = Some(Arc::from(html.into_bytes()));
        }
        pane
    }

    fn check_lock(&mut self) -> bool {
        if self
            .mail_generation
            .is_some_and(|g| !robotou_vault::Keyring::shared().is_generation_unlocked(g))
        {
            self.invalidate();
            self.mail_generation = None;
            self.image_cache = None;
            self.data = None;
            self.error = Some(t!("Mail preview locked. Reopen the message."));
            return true;
        }
        false
    }
    fn request(&mut self, width: u32, height: u32) {
        if self.error.is_some() {
            return;
        }
        // PDF rasterization depends only on width. Resizing the terminal dock
        // changes the visible rows without invalidating the page.
        let height = if self.kind == Kind::Pdf {
            64
        } else {
            height.clamp(64, 4096)
        };
        let request = (width.clamp(64, 4096), height, self.page);
        if self.rendered_request == Some(request)
            && self.resize.is_none()
            && self.snapshot.is_none()
        {
            return;
        }
        self.queue_render(request, Instant::now());
    }

    fn queue_render(&mut self, request: RenderRequest, now: Instant) {
        if self.data.is_none()
            || self.resize.is_some_and(|(size, _)| size == request)
            || self.snapshot.as_ref().is_some_and(|s| s.request == request)
        {
            return;
        }
        let resizing = self.resize.is_some() || self.snapshot.is_some() || self.picture.is_some();
        self.cancel_render();
        // Going back to the original geometry during a drag needs no new process.
        if self.rendered_request == Some(request) {
            return;
        }
        if resizing {
            // Retain only a small frame of this very page during reflow. The
            // desktop painter clips it to the new viewport without making a copy.
            if self
                .picture
                .as_ref()
                .is_some_and(|p| p.rgba.len() > SMALL_PAGE)
            {
                self.picture = None;
                self.rendered_request = None;
            }
            self.resize = Some((request, now + RESIZE_DELAY));
        } else {
            self.start_render(request);
        }
    }

    fn take_resize(&mut self, now: Instant) -> Option<RenderRequest> {
        let (request, deadline) = self.resize?;
        if now < deadline {
            return None;
        }
        self.resize = None;
        Some(request)
    }

    fn start_render(&mut self, request: RenderRequest) {
        if let Some(data) = &self.data {
            let loader = if self.mail_generation.is_some() {
                robotou_core::graphics::mail_images()
            } else if self.path.is_some() && self.image_cache.is_some() {
                Some(robotou_web_images::inline as robotou_core::graphics::MailImages)
            } else {
                None
            };
            let cache = loader.map(|load| {
                (
                    self.image_cache
                        .get_or_insert_with(Default::default)
                        .clone(),
                    load,
                )
            });
            let kind = if self.script_document() && !self.scripts_disabled {
                Kind::ScriptedHtml
            } else {
                self.kind
            };
            let events = (kind == Kind::ScriptedHtml).then(|| {
                let (live, events) = live::Live::new();
                if let Some(saved) = &self.live_resume {
                    live.send(serde_json::json!({"t":"restore","saved":saved}));
                }
                self.live = Some(live);
                events
            });
            self.snapshot = Some(Snapshot::start(kind, data.clone(), request, cache, events));
        }
    }

    fn cancel_render(&mut self) {
        if self.live.take().is_some() {
            self.rendered_request = None;
        }
        self.resize = None;
        if let Some(snapshot) = self.snapshot.take() {
            snapshot.stop();
        }
    }

    fn discard_pixels(&mut self) {
        self.cancel_render();
        self.picture = None;
        self.buttons.clear();
        self.rendered_request = None;
    }

    fn invalidate(&mut self) {
        self.live_resume = None;
        self.discard_pixels();
        self.error = None;
        self.scroll = 0;
    }

    fn max_scroll(&self) -> u32 {
        self.picture.as_ref().map_or(0, |picture| {
            picture.height.saturating_sub(self.visible_pixels)
        })
    }

    fn jump_to(&mut self, y: u32) {
        if let Some(live) = &self.live {
            live.send(serde_json::json!({"t":"jump","y":y}));
            return;
        }
        if let Some(picture) = self
            .picture
            .as_ref()
            .filter(|p| p.pages > 1 && self.kind != Kind::Pdf)
        {
            let stride = (15_000_000 / picture.width.max(1)).min(10_000);
            let page = (y / stride + 1).min(picture.pages as u32);
            if page as usize != self.page {
                self.page = page as usize;
                self.invalidate();
                self.scroll = y % stride;
                return;
            }
            self.scroll = (y % stride).min(self.max_scroll());
        } else {
            self.scroll = y.min(self.max_scroll());
        }
    }

    fn scroll_by(&mut self, pixels: i64) {
        if self.kind != Kind::Pdf && self.picture.is_some() && self.page_count > 1 {
            if pixels > 0 && self.scroll == self.max_scroll() && self.page < self.page_count {
                self.turn(1);
                return;
            }
            if pixels < 0 && self.scroll == 0 && self.page > 1 {
                self.turn(-1);
                self.scroll = u32::MAX;
                return;
            }
        }
        self.scroll = (i64::from(self.scroll).saturating_add(pixels))
            .clamp(0, i64::from(self.max_scroll())) as u32;
    }

    // Markdown has already been converted to HTML here. Only an actual
    // HTML file can opt into page scripts, never a memo, mail or Markdown.
    fn script_document(&self) -> bool {
        cfg!(feature = "desktop")
            && self.kind == Kind::Html
            && self
                .path
                .as_deref()
                .is_some_and(|path| matches!(Kind::for_path(path), Ok(Kind::Html)))
    }

    fn can_load_images(&self) -> bool {
        self.path.is_some() && self.kind == Kind::Html && self.has_https_images
    }

    fn controls(&mut self, area: Rect, buf: &mut Buffer) {
        use unicode_width::UnicodeWidthStr;
        self.buttons.clear();
        let compact = area.width < 58;
        let ready = self.picture.is_some();
        let max_scroll = self.max_scroll();
        let offer_images = self.can_load_images() && self.image_cache.is_none();
        let offer_scripts = self.script_document();
        let mut x = 0;
        let mut add = |label: String, key: Option<KeyCode>, enabled: bool| {
            let len = label.width() as u16;
            if x + len > area.width {
                return;
            }
            let mut style = Style::default().fg(Color::Gray);
            if let Some(key) = key {
                style = if enabled {
                    Style::default()
                        .bg(Color::Rgb(32, 53, 72))
                        .fg(Color::LightCyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                if enabled {
                    self.buttons.push(Button {
                        columns: x..x + len,
                        key,
                    });
                }
            }
            buf.set_string(area.x + x, area.y, label, style);
            x += len + 1;
        };
        if self.path.is_some() && self.kind != Kind::Pdf {
            add(
                if compact {
                    " e ".into()
                } else {
                    format!(" e {} ", t!("Edit source"))
                },
                Some(KeyCode::Char('e')),
                true,
            );
        }
        if cfg!(feature = "desktop") && self.path.as_deref().is_some_and(is_markdown) {
            add(
                format!(" v {} ", t!("Visual edit")),
                Some(KeyCode::Char('v')),
                true,
            );
        }
        if offer_scripts {
            let label = if self.scripts_disabled {
                t!("Run scripts")
            } else {
                t!("Disable scripts")
            };
            add(
                if compact {
                    format!(" j JS{} ", if self.scripts_disabled { "○" } else { "●" })
                } else {
                    format!(" j {label} ")
                },
                Some(KeyCode::Char('j')),
                true,
            );
        }
        if offer_images {
            add(
                if compact {
                    " i HTTPS ".into()
                } else {
                    format!(" i {} ", t!("Load HTTPS images"))
                },
                Some(KeyCode::Char('i')),
                true,
            );
        }
        if self.kind == Kind::Pdf || self.page_count > 1 {
            let pages = if self.page_count == 0 {
                "…".into()
            } else {
                self.page_count.to_string()
            };
            add(
                if compact {
                    " ← ".into()
                } else {
                    format!(" ← {} ", t!("Previous page"))
                },
                Some(KeyCode::Left),
                ready && self.page > 1,
            );
            add(format!("{}/{}", self.page, pages), None, true);
            add(
                if compact {
                    " → ".into()
                } else {
                    format!(" {} → ", t!("Next page"))
                },
                Some(KeyCode::Right),
                ready && self.page < self.page_count,
            );
        }
        add(
            if compact {
                " F5 ".into()
            } else {
                format!(" F5 {} ", t!("Render again"))
            },
            Some(KeyCode::F(5)),
            self.data.is_some() && (self.snapshot.is_none() || self.live.is_some()),
        );
        if max_scroll > 0 {
            add(" ↑ ".into(), Some(KeyCode::PageUp), self.scroll > 0);
            add(
                " ↓ ".into(),
                Some(KeyCode::PageDown),
                self.scroll < max_scroll,
            );
        }
    }

    fn follow(&mut self, index: usize, ctx: &mut Ctx) {
        if self.check_lock() {
            return;
        }
        if self.memo {
            self.clear_link();
        }
        let Some(link) = self.picture.as_ref().and_then(|p| p.links.get(index)) else {
            return;
        };
        if let Some(y) = link.anchor {
            self.jump_to(y);
        } else if !link.href.starts_with('#') {
            if self.mail_generation.is_some() {
                if !robotou_core::links::open_in_system_browser(&link.href) {
                    ctx.notify(t!("Cannot open this web link."));
                }
            } else if self.memo {
                ctx.run("file.follow_memo_link", vec![link.href.clone()]);
            } else if let Some(path) = &self.path {
                ctx.run(
                    "file.follow_preview_link",
                    vec![path.to_string_lossy().into_owned(), link.href.clone()],
                );
            }
        }
    }
    fn turn(&mut self, delta: isize) {
        let pages = self.picture.as_ref().map_or(0, |picture| picture.pages);
        if pages == 0 {
            return;
        }
        let page = (self.page as isize + delta).clamp(1, pages as isize) as usize;
        if page != self.page {
            self.page = page;
            self.invalidate();
        }
    }
}

#[cfg(feature = "mail")]
pub(crate) fn mail_body(
    html: String,
    generation: u64,
) -> Box<dyn robotou_core::graphics::HtmlBody> {
    // A fixed-width newsletter should reflow inside a split mail reader.
    let mut html = html;
    html.push_str("<style>body{overflow-wrap:anywhere} img,table,pre{max-width:100%!important} img{height:auto!important} pre{white-space:pre-wrap}</style>");
    let mut pane = RichPane::html(String::new(), html);
    pane.mail_generation = Some(generation);
    Box::new(pane)
}

#[cfg(feature = "mail")]
impl robotou_core::graphics::HtmlBody for RichPane {
    fn link_at(
        &self,
        column: u16,
        row: u16,
        top: usize,
    ) -> Option<robotou_core::graphics::HtmlLink> {
        use robotou_core::graphics::HtmlLink;
        let picture = self.picture.as_ref()?;
        let link = &picture.links[picture.link_at(column, row, top.try_into().ok()?)?];
        Some(match link.anchor {
            Some(y) => HtmlLink::Anchor(y as usize),
            None => HtmlLink::Url(link.href.clone()),
        })
    }

    fn tick(&mut self) -> bool {
        Pane::tick(self)
    }

    fn paint(&mut self, area: Rect, first: usize) -> robotou_core::graphics::HtmlFrame {
        use robotou_core::graphics::HtmlFrame;
        let Some((cw, ch)) = robotou_core::graphics::cell_size() else {
            return HtmlFrame::Failed;
        };
        if self.check_lock() || self.error.is_some() {
            return HtmlFrame::Failed;
        }
        let width = u32::from(area.width) * u32::from(cw);
        let height = u32::from(area.height) * u32::from(ch);
        self.request(width, height);
        let Some(pic) = &self.picture else {
            return HtmlFrame::Loading;
        };
        let pos = robotou_core::ScrollPosition::new(pic.height as usize, height as usize, first);
        robotou_core::graphics::raster(
            area,
            pic.width,
            pic.height,
            robotou_core::graphics::Raster::MailBody {
                rgba: Arc::clone(&pic.rgba),
                top: pos.first as u32,
            },
        );
        HtmlFrame::Ready(pos)
    }
}

impl Drop for RichPane {
    fn drop(&mut self) {
        self.cancel_render();
    }
}

impl Pane for RichPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Preview
    }

    fn title(&self) -> String {
        format!("{} · {}", self.title, t!("rich preview"))
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        _focused: bool,
        _scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        self.buttons.clear();
        if area.is_empty() {
            return;
        }
        self.check_lock();
        let Some((cell_width, cell_height)) = robotou_core::graphics::cell_size() else {
            buf.set_stringn(
                area.x,
                area.y,
                t!("Rich preview is available in the GUI window."),
                usize::from(area.width),
                Style::default().fg(Color::Yellow),
            );
            return;
        };
        let body = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(1),
        );
        if body.is_empty() {
            return;
        }
        let width = u32::from(area.width) * u32::from(cell_width);
        let height = u32::from(body.height) * u32::from(cell_height);
        self.visible_pixels = height.max(1);
        self.hidden_since = None;
        self.request(width, height);
        if self.picture.is_some() {
            self.scroll = self.scroll.min(self.max_scroll());
        }
        self.controls(area, buf);
        let area = body;
        if let Some(error) = &self.error {
            buf.set_stringn(
                area.x,
                area.y,
                error,
                usize::from(area.width),
                Style::default().fg(Color::Red),
            );
            return;
        }
        let Some(picture) = &self.picture else {
            buf.set_stringn(
                area.x,
                area.y,
                t!("Rendering rich preview…"),
                usize::from(area.width),
                Style::default(),
            );
            return;
        };
        robotou_core::graphics::raster(
            area,
            picture.width,
            picture.height,
            if self.memo {
                robotou_core::graphics::Raster::MemoBody {
                    rgba: Arc::clone(&picture.rgba),
                    top: self.scroll,
                }
            } else {
                robotou_core::graphics::Raster::Page {
                    rgba: Arc::clone(&picture.rgba),
                    top: self.scroll,
                    dark: self.kind == Kind::Markdown
                        || self.path.as_deref().is_some_and(is_markdown),
                }
            },
        );
    }

    fn wants_esc(&self) -> bool {
        self.live.as_ref().is_some_and(live::Live::focus)
    }

    fn popup_key(&mut self, key: KeyEvent, _: &mut Ctx) -> Handled {
        if let Some(live) = self.live.as_mut().filter(|l| l.focus()) {
            return live.key(key);
        }
        Handled::No
    }

    fn popup_paste(&mut self, text: &str, ctx: &mut Ctx) -> Handled {
        if let Some(live) = self.live.as_ref().filter(|l| l.focus()) {
            if text.len() <= 4096 {
                live.send(serde_json::json!({"t":"paste","text":text}));
            } else {
                ctx.notify(t!("Paste up to 4 KiB at a time in an HTML preview."));
            }
            return Handled::Yes;
        }
        Handled::No
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        let scroll = matches!(
            key.code,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
        );
        let tab = matches!(key.code, KeyCode::Tab | KeyCode::BackTab) && !self.has_links();
        if let Some(live) = self
            .live
            .as_mut()
            .filter(|live| live.focus() || scroll || tab)
        {
            if live.key(key) == Handled::Yes {
                return Handled::Yes;
            }
        }
        let line = robotou_core::graphics::cell_size().map_or(24, |(_, height)| u32::from(height));
        match key.code {
            KeyCode::Tab | KeyCode::BackTab
                if self.path.is_some() || self.memo || self.mail_generation.is_some() =>
            {
                let Some(p) = &self.picture else {
                    return Handled::No;
                };
                if p.links.is_empty() {
                    return Handled::No;
                }
                let n = p.links.len();
                let at = if key.code == KeyCode::BackTab {
                    (self.selected_link.unwrap_or(0) + n - 1) % n
                } else {
                    self.selected_link.map_or(0, |i| (i + 1) % n)
                };
                self.selected_link = Some(at);
                self.scroll = p.links[at].y.saturating_sub(line).min(self.max_scroll());
            }
            KeyCode::Enter if self.selected_link.is_some() => {
                self.follow(self.selected_link.unwrap(), ctx)
            }
            KeyCode::Char('j') if key.modifiers.is_empty() && self.script_document() => {
                if key.kind == ratatui::crossterm::event::KeyEventKind::Press {
                    self.scripts_disabled = !self.scripts_disabled;
                    self.page = 1;
                    self.page_count = 0;
                    self.invalidate();
                }
            }
            KeyCode::Char('i') if key.modifiers.is_empty() && self.can_load_images() => {
                self.image_cache = Some(Default::default());
                self.invalidate();
            }
            #[cfg(feature = "desktop")]
            KeyCode::Char('v')
                if key.modifiers.is_empty() && self.path.as_deref().is_some_and(is_markdown) =>
            {
                ctx.run(
                    "file.edit_markdown",
                    vec![self.path.as_ref().unwrap().to_string_lossy().into_owned()],
                );
            }
            KeyCode::Char('e') if key.modifiers.is_empty() && self.kind != Kind::Pdf => {
                let Some(path) = &self.path else {
                    return Handled::No;
                };
                ctx.run(
                    "file.edit_source",
                    vec![path.to_string_lossy().into_owned()],
                );
            }
            KeyCode::Up => self.scroll_by(-i64::from(line)),
            KeyCode::Down => self.scroll_by(i64::from(line)),
            KeyCode::Home => self.scroll_by(-i64::MAX),
            KeyCode::End => self.scroll_by(i64::MAX),
            KeyCode::PageUp if self.scroll == 0 && self.kind == Kind::Pdf => self.turn(-1),
            KeyCode::PageDown if self.scroll == self.max_scroll() && self.kind == Kind::Pdf => {
                self.turn(1)
            }
            KeyCode::PageUp => self.scroll_by(-i64::from(
                self.visible_pixels.saturating_sub(line).max(line),
            )),
            KeyCode::PageDown => self.scroll_by(i64::from(
                self.visible_pixels.saturating_sub(line).max(line),
            )),
            KeyCode::Left | KeyCode::Char('[') => self.turn(-1),
            KeyCode::Right | KeyCode::Char(']') => self.turn(1),
            KeyCode::F(5)
                if self.data.is_some() && (self.snapshot.is_none() || self.live.is_some()) =>
            {
                self.invalidate()
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn handle_mouse(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Handled {
        let line = robotou_core::graphics::cell_size().map_or(24, |(_, height)| u32::from(height));
        if let Some(live) = &mut self.live {
            let pressed = event.kind == MouseEventKind::Down(MouseButton::Left);
            if pressed && event.row == 0 {
                live.blur();
            } else {
                if pressed {
                    self.selected_link = None;
                    // Only a physical click can request workspace navigation.
                    // Hash links remain in the page so its own handlers run.
                    let link = self.picture.as_ref().and_then(|pic| {
                        let i = pic.link_at(event.column, event.row - 1, 0)?;
                        (!pic.links[i].href.starts_with('#')).then_some(i)
                    });
                    if let Some(i) = link {
                        if !ctx.double_click() {
                            self.follow(i, ctx);
                        }
                        return Handled::Yes;
                    }
                }
                return live.mouse(event, ctx.double_click());
            }
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) if event.row == 0 => {
                if let Some(key) = self
                    .buttons
                    .iter()
                    .find(|b| b.columns.contains(&event.column))
                    .map(|b| b.key)
                {
                    return self.handle_key(key.into(), ctx);
                }
            }
            MouseEventKind::Down(MouseButton::Left)
                if self.path.is_some() || self.memo || self.mail_generation.is_some() =>
            {
                if !ctx.double_click() {
                    if let Some(index) = self.picture.as_ref().and_then(|pic| {
                        pic.link_at(event.column, event.row.saturating_sub(1), self.scroll)
                    }) {
                        self.follow(index, ctx);
                    }
                }
            }
            MouseEventKind::ScrollUp => self.scroll_by(-i64::from(line * 3)),
            MouseEventKind::ScrollDown => self.scroll_by(i64::from(line * 3)),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn set_preview_visible(&mut self, visible: bool) {
        if visible {
            self.hidden_since = None;
            return;
        }
        if self.live.is_some() {
            self.discard_pixels();
            return;
        }
        self.cancel_render();
        // Keep small finished pages warm for rapid tab switches. Never start
        // or finish a renderer in the background just to populate the cache.
        if let Some(picture) = &self.picture {
            let since = self.hidden_since.get_or_insert_with(Instant::now);
            if picture.rgba.len() <= SMALL_PAGE && since.elapsed() < WARM_TAB {
                return;
            }
        }
        self.discard_pixels();
    }

    fn tick(&mut self) -> bool {
        if self.check_lock() {
            return true;
        }
        let mut changed = false;
        let loaded = self.load.as_ref().map(Receiver::try_recv);
        match loaded {
            Some(Ok(Ok(data))) => {
                if self.data.is_some() {
                    self.invalidate();
                }
                self.image_cache = None;
                self.has_https_images = self.kind == Kind::Html
                    && data.windows(4).any(|w| w.eq_ignore_ascii_case(b"<img"))
                    && data.windows(8).any(|w| w.eq_ignore_ascii_case(b"https://"));
                self.data = Some(Arc::from(data));
                self.load = None;
                changed = true;
            }
            Some(Ok(Err(error))) => {
                self.error = Some(error);
                self.load = None;
                changed = true;
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.error = Some(t!("Cannot read this file for rich preview."));
                self.load = None;
                changed = true;
            }
            Some(Err(TryRecvError::Empty)) => {}
            None => {}
        }
        if self.resize.is_some() {
            if let Some(request) = self.take_resize(Instant::now()) {
                self.start_render(request);
                changed = true;
            }
        }
        let rendered = self
            .snapshot
            .as_ref()
            .map(|snapshot| (snapshot.request, snapshot.rx.try_recv()));
        match rendered {
            Some((request, Ok(Ok(mut picture)))) => {
                // The first frame precedes the queued restore event. A resize
                // during startup must not replace the last interactive frame.
                if self.live.is_some() && picture.resume.is_some() {
                    self.live_resume = picture.resume.take();
                }
                if self.live.is_none()
                    || self.selected_link.is_some_and(|i| {
                        self.picture
                            .as_ref()
                            .and_then(|p| p.links.get(i))
                            .map(|l| &l.href)
                            != picture.links.get(i).map(|l| &l.href)
                    })
                {
                    self.selected_link = None;
                }
                self.page_count = picture.pages;
                let anchor = self
                    .fragment
                    .take()
                    .and_then(|id| picture.anchors.get(&id).copied());
                if self.kind != Kind::Pdf {
                    self.page = self.page.min(picture.pages.max(1));
                }
                self.picture = Some(picture);
                self.rendered_request = Some(request);
                if self.live.is_none() {
                    self.snapshot = None;
                }
                self.scroll = self.scroll.min(self.max_scroll());
                if let Some(top) = anchor {
                    self.jump_to(top);
                }
                changed = true;
            }
            Some((_, Ok(Err(error)))) => {
                self.discard_pixels();
                self.error = Some(error);
                changed = true;
            }
            Some((_, Err(TryRecvError::Disconnected))) => {
                self.discard_pixels();
                self.error = Some(t!("Rich preview renderer stopped."));
                changed = true;
            }
            Some((_, Err(TryRecvError::Empty))) => {}
            None => {}
        }
        changed
    }

    fn hints(&self) -> Vec<(String, String)> {
        if self.wants_esc() {
            return vec![
                ("Esc".into(), t!("Return to preview controls")),
                ("F5".into(), t!("Render again")),
            ];
        }
        let mut hints = vec![
            ("↑/↓".into(), t!("Scroll document")),
            ("F5".into(), t!("Render again")),
        ];
        if (self.path.is_some() || self.mail_generation.is_some()) && self.has_links() {
            hints.insert(0, ("Tab / Enter".into(), t!("Select / open link")));
        }
        if self.path.is_some() && self.kind != Kind::Pdf {
            hints.insert(0, ("e".into(), t!("Edit source")));
            if self.script_document() {
                hints.push((
                    "j".into(),
                    if self.scripts_disabled {
                        t!("Run scripts")
                    } else {
                        t!("Disable scripts")
                    },
                ));
            }
        }
        if self.kind == Kind::Pdf || self.page_count > 1 {
            hints.insert(0, ("←/→".into(), t!("Change page")));
        }
        hints
    }

    fn status(&self) -> Option<String> {
        if self.live.as_ref().is_some_and(live::Live::focus) {
            return Some(t!("Interactive HTML · Esc returns to preview controls"));
        }
        if let Some(l) = self
            .selected_link
            .and_then(|i| self.picture.as_ref()?.links.get(i))
        {
            return Some(
                l.href
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(150)
                    .collect(),
            );
        }
        if self.kind == Kind::Pdf || self.page_count > 1 {
            let pages = self.page_count;
            Some(format!(
                "{} {}/{} · {}",
                t!("page"),
                self.page,
                pages.max(self.page),
                t!("←/→ change page · ↑/↓ scroll · F5 reload")
            ))
        } else {
            Some(if self.live.is_some() {
                t!("Click to interact · F5 reload")
            } else {
                t!("read only · ↑/↓ scroll · F5 reload")
            })
        }
    }

    fn open_file_paths(&self) -> Vec<PathBuf> {
        self.path.iter().cloned().collect()
    }

    fn active_file_operations(&self) -> Vec<PathBuf> {
        if self.load.is_some() {
            self.open_file_paths()
        } else {
            Vec::new()
        }
    }

    fn prepare_close(&mut self) {
        self.cancel_render();
    }
}

fn renderer() -> std::io::Result<Command> {
    let mut child = Command::new(std::env::current_exe()?);
    child.arg("__render_v1");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        child
            .process_group(0)
            .env("GDK_SCALE", "1")
            .env("GDK_DPI_SCALE", "1");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        child.creation_flags(0x08000000);
    }
    Ok(child)
}

fn terminate(child: &mut std::process::Child) {
    // This worker owns an isolated group. Reap Poppler and WebKit
    // helpers too, before the child PID can be reused.
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{kill_process_group, Pid, Signal};
        let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn rasterize(
    kind: Kind,
    data: Arc<[u8]>,
    request: RenderRequest,
    cancel: &AtomicBool,
) -> Result<Picture, String> {
    let data = if kind == Kind::Markdown {
        let html = super::markdown::render(&String::from_utf8_lossy(&data))
            .map_err(|_| t!("Markdown exceeds the preview limit."))?;
        if html.len() as u64 > FILE_LIMIT {
            return Err(t!("Rich preview is limited to 16 MiB."));
        }
        Arc::from(html.into_bytes())
    } else {
        data
    };
    let mut child = renderer()
        .map_err(|_| t!("Rich preview renderer stopped."))?
        .args([
            kind.argument(),
            &request.0.to_string(),
            &request.1.to_string(),
            &request.2.to_string(),
        ])
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| t!("Rich preview renderer stopped."))?;
    let mut stdin = child.stdin.take().unwrap();
    let started = Instant::now();
    std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_picture(stdout));
    });
    loop {
        if cancel.load(Ordering::Acquire) || started.elapsed() > Duration::from_secs(35) {
            terminate(&mut child);
            return Err(t!("Rich preview stopped."));
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = rx
                    .recv_timeout(Duration::from_secs(1))
                    .map_err(|_| t!("Rich preview renderer stopped."))?;
                if !status.success() {
                    return Err(if kind == Kind::Pdf {
                        t!("Cannot render this PDF page.")
                    } else {
                        t!("Cannot render HTML. Check the system WebView.")
                    });
                }
                let picture = output?;
                if kind == Kind::Pdf && picture.width.abs_diff(request.0) > 1 {
                    let height =
                        (request.0 as u64 * picture.height as u64 / picture.width as u64).max(1);
                    if height * request.0 as u64 > MAX_PIXELS as u64 {
                        return Err(t!("Rich preview returned too many pixels."));
                    }
                    let original = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(
                        picture.width,
                        picture.height,
                        &picture.rgba[..],
                    )
                    .unwrap();
                    let resized = image::imageops::resize(
                        &original,
                        request.0,
                        height as u32,
                        image::imageops::FilterType::Triangle,
                    );
                    return Ok(Picture {
                        resume: None,
                        anchors: Default::default(),
                        links: Vec::new(),
                        width: request.0,
                        height: height as u32,
                        rgba: Arc::new(resized.into_raw()),
                        pages: picture.pages,
                    });
                }
                return Ok(picture);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return Err(t!("Rich preview renderer stopped.")),
        }
    }
}

// Validate dimensions before allocating. Stream straight into the vector
// shared with the desktop painter, avoiding a second copy of the entire page.
fn read_picture(input: impl Read) -> Result<Picture, String> {
    let invalid = || t!("Rich preview returned invalid pixels.");
    let mut reader = BufReader::new(input);
    let picture = read_frame(&mut reader)?;
    if !reader.fill_buf().map_err(|_| invalid())?.is_empty() {
        return Err(invalid());
    }
    Ok(picture)
}

fn read_frame(reader: &mut impl BufRead) -> Result<Picture, String> {
    let invalid = || t!("Rich preview returned invalid pixels.");
    let mut line = Vec::new();
    reader
        .by_ref()
        .take(MAX_HEADER)
        .read_until(b'\n', &mut line)
        .map_err(|_| invalid())?;
    if line.last() != Some(&b'\n') {
        return Err(invalid());
    }
    let header: serde_json::Value = serde_json::from_slice(&line).map_err(|_| invalid())?;
    let number = |name| {
        header[name]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|v| *v > 0)
            .ok_or_else(|| t!("Rich preview returned invalid pixels."))
    };
    let width = number("width")?;
    let height = number("height")?;
    let pages = header["pages"].as_u64().unwrap_or(0) as usize;
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| (pixels <= MAX_PIXELS).then_some(pixels))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| t!("Rich preview returned too many pixels."))?;
    let mut rgba = vec![0; len];
    reader.read_exact(&mut rgba).map_err(|_| invalid())?;
    Ok(Picture {
        resume: header["resume"]
            .as_str()
            .filter(|s| s.len() <= 8192)
            .map(str::to_owned),
        anchors: serde_json::from_value(header["anchors"].clone()).unwrap_or_default(),
        links: serde_json::from_value(header["links"].clone()).unwrap_or_default(),
        width,
        height,
        pages,
        rgba: Arc::new(rgba),
    })
}

impl crate::app::App {
    pub(crate) fn desktop_document(path: &Path) -> bool {
        #[cfg(all(feature = "desktop", target_os = "linux"))]
        if super::media::supported(path) {
            return robotou_core::graphics::cell_size().is_some();
        }
        robotou_core::graphics::cell_size().is_some()
            && (Kind::for_path(path).is_ok()
                || robotou_core::links::preview_image_mime(path).is_some())
    }

    pub(crate) fn focus_preview_editor(&mut self, path: &Path) -> Result<(), String> {
        if !self.allow_leave_focused() {
            return Err(t!("Not available now"));
        }
        if !self.ws.select_tab_named("code") {
            return Err(t!("no code tab to open the file in"));
        }
        self.after_tab_change();
        let owner = self
            .ws
            .active_tab()
            .layout
            .pane_ids()
            .into_iter()
            .find(|id| {
                self.panes.get(id).is_some_and(|pane| {
                    pane.kind() == robotou_core::PaneKind::Editor
                        && pane.open_file_paths().iter().any(|p| p == path)
                })
            });
        if let Some(target) = owner.or_else(|| self.editor_target()) {
            self.focus_pane(target);
        } else {
            self.show_in_editor("editor.next_tab", vec![]);
        }
        self.preview_editor_mut(self.focused_id()).map(|_| ())
    }

    pub(crate) fn preview_editor_mut(
        &mut self,
        id: robotou_core::PaneId,
    ) -> Result<&mut robotou_editor::EditorPane, String> {
        self.panes
            .get_mut(&id)
            .and_then(|p| {
                (p.as_mut() as &mut dyn std::any::Any).downcast_mut::<robotou_editor::EditorPane>()
            })
            .ok_or_else(|| t!("Not available now"))
    }

    pub(crate) fn preview_rich_command(&mut self, args: &[String]) -> Result<(), String> {
        let (path, _) = self.selected_preview_path(args)?;
        self.preview_document(path)
    }

    pub(crate) fn preview_document(&mut self, path: PathBuf) -> Result<(), String> {
        self.preview_document_at(path, None)
    }

    pub(super) fn preview_document_at(
        &mut self,
        path: PathBuf,
        fragment: Option<String>,
    ) -> Result<(), String> {
        #[cfg(all(feature = "desktop", target_os = "linux"))]
        if super::media::supported(&path) {
            return self.open_media(path);
        }
        #[cfg(feature = "desktop")]
        if robotou_core::links::preview_image_mime(&path).is_some() {
            self.focus_preview_editor(&path)?;
            return self.open_image_tab(path);
        }
        let kind = Kind::for_path(&path)?;
        let read = self.preview_window_reader(&path)?;
        let data = if kind != Kind::Pdf {
            self.panes
                .values()
                .find_map(|pane| pane.open_file_text(&path))
        } else {
            None
        };
        let title = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let read: ReadFile = if let Some(text) = data {
            let bytes = text.into_bytes();
            Arc::new(move |limit| {
                if bytes.len() as u64 <= limit {
                    Ok(bytes.clone())
                } else {
                    Err(std::io::ErrorKind::FileTooLarge.into())
                }
            })
        } else {
            read
        };
        let (kind, read) = if kind == Kind::Pdf {
            (kind, read)
        } else {
            (
                Kind::Html,
                self.linked_reader(&path, read, kind == Kind::Markdown)?,
            )
        };
        let mut pane = RichPane::loading(title, path.clone(), kind, read);
        pane.fragment = fragment;
        self.focus_preview_editor(&path)?;
        self.preview_editor_mut(self.focused_id())?
            .show_preview(path, Box::new(pane));
        Ok(())
    }

    pub fn open_rich_html(&mut self, title: String, html: String, generation: u64) {
        let mut pane = RichPane::html(title, html);
        pane.mail_generation = Some(generation);
        self.open_in_stack(Box::new(pane));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(feature = "desktop")]
    fn scripts_are_enabled_only_in_html_file_previews_and_toggle_per_document() {
        let mut pane = RichPane::html("mail".into(), "<p>mail</p>".into());
        assert!(!pane.script_document());
        pane.path = Some("readme.md".into());
        assert!(!pane.script_document());
        pane.path = Some("docs/architecture/workspace-ux.HTML".into());
        assert!(pane.script_document() && !pane.scripts_disabled);
        pane.handle_key(KeyCode::Char('j').into(), &mut Ctx::new());
        assert!(pane.scripts_disabled);
        pane.handle_key(KeyCode::Char('j').into(), &mut Ctx::new());
        assert!(!pane.scripts_disabled);
        assert!(!RichPane::memo("note", None).script_document());
    }

    #[test]
    fn https_images_require_an_explicit_action_on_a_file() {
        let mut pane = RichPane::html(
            "preview".into(),
            "<img src='https://example.org/a.png'>".into(),
        );
        pane.has_https_images = true;
        pane.handle_key(KeyCode::Char('i').into(), &mut Ctx::new());
        assert!(pane.image_cache.is_none());
        pane.path = Some("page.html".into());
        assert!(pane.image_cache.is_none());
        pane.handle_key(KeyCode::Char('i').into(), &mut Ctx::new());
        assert!(pane.image_cache.is_some());
    }

    #[test]
    fn resizing_does_not_cache_an_interrupted_image_load() {
        let cache = ImageCache::default();
        let data = Arc::<[u8]>::from(b"page".as_slice());
        assert!(cache
            .resolve(data.clone(), &AtomicBool::new(false), |_, stop| {
                stop.store(true, Ordering::Release);
                None
            })
            .is_none());
        let loaded = cache.resolve(data, &AtomicBool::new(false), |_, _| {
            Some(b"images".to_vec())
        });
        assert_eq!(loaded.as_deref(), Some(b"images".as_slice()));
    }

    #[test]
    fn a_new_document_starts_without_previous_images_or_permission() {
        let mut pane = RichPane::html("preview".into(), "old".into());
        pane.path = Some("page.html".into());
        pane.image_cache = Some(Default::default());
        let (tx, rx) = mpsc::channel();
        let next = b"<img src='https://example.org/new.png'>";
        tx.send(Ok(next.to_vec())).unwrap();
        pane.load = Some(rx);
        assert!(pane.tick());
        assert!(pane.can_load_images() && pane.image_cache.is_none());
        assert_eq!(pane.data.as_deref(), Some(next.as_slice()));
    }

    #[test]
    fn linked_heading_scrolls_once_when_the_new_file_is_rendered() {
        let mut pane = RichPane::html("sample".into(), "test".into());
        pane.fragment = Some("section".into());
        let (tx, rx) = mpsc::channel();
        pane.snapshot = Some(Snapshot {
            request: (1, 8, 1),
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        let mut frame = br#"{"width":1,"height":100,"anchors":{"section":60}}"#.to_vec();
        frame.push(10);
        frame.resize(frame.len() + 400, 255);
        tx.send(read_picture(&frame[..])).unwrap();
        assert!(pane.tick());
        assert_eq!(pane.scroll, 60);
        assert!(pane.fragment.is_none());
    }

    #[test]
    fn renderer_frame_has_exactly_one_bounded_rgba_image() {
        let frame = |w: u32, h: u32, n: usize| {
            let mut b = serde_json::json!({"width":w,"height":h,"pages":3})
                .to_string()
                .into_bytes();
            b.push(10);
            b.resize(b.len() + n, 255);
            read_picture(&b[..])
        };
        assert_eq!(frame(2, 1, 8).unwrap().pages, 3);
        assert!(frame(2, 1, 7).is_err());
        assert!(frame(1, 1, 8).is_err());
        assert!(frame(0, 1, 0).is_err());
        assert!(frame(u32::MAX, u32::MAX, 0).is_err());
        assert!(read_picture(std::io::repeat(b'x')).is_err());
        assert!(read_picture(&b"{\"width\":4001,\"height\":4000}\n"[..]).is_err());
    }
    #[test]
    fn pdf_navigation_bounds_and_invalidation() {
        let mut pane = RichPane::html("document".into(), "".into());
        pane.kind = Kind::Pdf;
        pane.picture = Some(Picture {
            resume: None,
            anchors: Default::default(),
            links: Vec::new(),
            width: 1,
            height: 2,
            pages: 2,
            rgba: Arc::new(vec![255; 8]),
        });
        pane.scroll_by(1000);
        assert_eq!(pane.scroll, 1);
        pane.turn(-1);
        assert_eq!(pane.page, 1);
        pane.turn(1);
        assert_eq!(pane.page, 2);
        assert_eq!(pane.scroll, 0);
        assert!(pane.picture.is_none());
    }

    #[test]
    fn page_controls_follow_the_pane_and_ignore_disabled_buttons() {
        use ratatui::crossterm::event::KeyModifiers;
        for width in [24, 90] {
            let mut pane = RichPane::html("test".into(), String::new());
            pane.kind = Kind::Pdf;
            pane.page_count = 2;
            pane.picture = Some(Picture {
                resume: None,
                anchors: Default::default(),
                links: Vec::new(),
                width: 1,
                height: 4,
                pages: 2,
                rgba: Arc::new(vec![0; 16]),
            });
            let area = Rect::new(19, 5, width, 6);
            let mut buf = Buffer::empty(area);
            pane.controls(area, &mut buf);
            assert!(!pane.buttons.iter().any(|b| b.key == KeyCode::Left));
            let next = pane
                .buttons
                .iter()
                .find(|b| b.key == KeyCode::Right)
                .unwrap()
                .columns
                .start;
            let click = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: next,
                row: 0,
                modifiers: KeyModifiers::NONE,
            };
            let mut ctx = Ctx::new();
            pane.handle_mouse(MouseEvent { row: 1, ..click }, &mut ctx);
            assert_eq!(pane.page, 1);
            pane.handle_mouse(click, &mut ctx);
            pane.handle_mouse(click, &mut ctx);
            assert_eq!(pane.page, 2);
            assert!(pane.picture.is_none());
            pane.controls(area, &mut buf);
            assert!(!pane.buttons.iter().any(|b| b.key == KeyCode::Right));
        }
    }
    #[test]
    fn expired_mail_cancels_pending_render_and_clears_pixels_and_controls() {
        let mut pane = RichPane::html("mail".into(), "<p>sample</p>".into());
        pane.mail_generation = Some(u64::MAX);
        pane.picture = Some(Picture {
            resume: None,
            anchors: Default::default(),
            links: Vec::new(),
            width: 1,
            height: 1,
            pages: 1,
            rgba: Arc::new(vec![255; 4]),
        });
        let area = Rect::new(0, 0, 80, 4);
        pane.controls(area, &mut Buffer::empty(area));
        assert!(!pane.buttons.is_empty());
        let (sender, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        pane.snapshot = Some(Snapshot {
            request: (80, 64, 1),
            rx,
            cancel: cancel.clone(),
        });
        assert!(pane.tick());
        assert!(cancel.load(Ordering::Acquire));
        assert!(sender.send(Err(String::new())).is_err());
        assert!(pane.buttons.is_empty());
        assert!(pane.picture.is_none() && pane.data.is_none());
        assert!(pane.error.is_some());
        pane.handle_key(KeyCode::F(5).into(), &mut Ctx::new());
        assert!(pane.error.is_some() && pane.snapshot.is_none());
    }

    #[test]
    fn hidden_pages_expire_without_resetting_page_or_scroll() {
        let mut pane = RichPane::html("sample".into(), "test".into());
        pane.kind = Kind::Pdf;
        pane.page = 2;
        pane.scroll = 20;
        pane.rendered_request = Some((64, 64, 2));
        pane.picture = Some(Picture {
            resume: None,
            anchors: Default::default(),
            links: Vec::new(),
            width: 64,
            height: 128,
            pages: 3,
            rgba: Arc::new(vec![255; 64 * 128 * 4]),
        });
        pane.set_preview_visible(false);
        assert!(pane.picture.is_some());
        pane.set_preview_visible(true);
        assert!(pane.hidden_since.is_none());
        pane.hidden_since = Some(Instant::now() - WARM_TAB);
        pane.set_preview_visible(false);
        assert!(pane.picture.is_none() && pane.rendered_request.is_none());
        assert_eq!((pane.page, pane.scroll), (2, 20));
        pane.set_preview_visible(true);
        let (tx, rx) = mpsc::channel();
        pane.snapshot = Some(Snapshot {
            request: (1024, 64, 2),
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        tx.send(Ok(Picture {
            resume: None,
            anchors: Default::default(),
            links: Vec::new(),
            width: 1024,
            height: 1025,
            pages: 3,
            rgba: Arc::new(vec![0; 1024 * 1025 * 4]),
        }))
        .unwrap();
        assert!(pane.tick());
        assert_eq!(pane.scroll, 20);
        pane.set_preview_visible(false);
        assert!(pane.picture.is_none());
        assert!(pane.data.is_some());
    }

    #[test]
    fn hidden_pending_page_cannot_deliver_late_pixels() {
        let mut pane = RichPane::html("sample".into(), "test".into());
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        pane.snapshot = Some(Snapshot {
            request: (80, 64, 1),
            rx,
            cancel: cancel.clone(),
        });
        pane.set_preview_visible(false);
        assert!(cancel.load(Ordering::Acquire));
        assert!(tx.send(Err("late".into())).is_err());
        assert!(!pane.tick());
    }

    fn ready_page() -> RichPane {
        let mut pane = RichPane::html("sample".into(), "<p>same message</p>".into());
        pane.picture = Some(Picture {
            resume: None,
            anchors: Default::default(),
            links: Vec::new(),
            width: 800,
            height: 900,
            pages: 1,
            rgba: Arc::new(vec![0; 800 * 900 * 4]),
        });
        pane.rendered_request = Some((800, 480, 1));
        pane.scroll = 120;
        pane
    }

    #[test]
    fn live_html_keeps_typing_in_the_page_and_releases_it_when_hidden() {
        let mut pane = ready_page();
        pane.path = Some("demo.html".into());
        let (live, inputs) = live::Live::new();
        pane.live = Some(live);
        let mut ctx = Ctx::new();
        assert_eq!(pane.handle_key(KeyCode::Tab.into(), &mut ctx), Handled::Yes);
        assert!(pane.wants_esc());
        assert_eq!(inputs.try_recv().unwrap()["key"], "Tab");
        for c in ['e', 'i', 'j'] {
            assert_eq!(
                pane.popup_key(KeyCode::Char(c).into(), &mut ctx),
                Handled::Yes
            );
            assert_eq!(inputs.try_recv().unwrap()["key"], c.to_string());
        }
        assert!(ctx.take_requests().is_empty());
        assert!(!pane.scripts_disabled);
        assert_eq!(pane.popup_key(KeyCode::Esc.into(), &mut ctx), Handled::Yes);
        assert!(!pane.wants_esc());
        pane.live_resume = Some("[0,10,[]]".into());
        pane.set_preview_visible(false);
        assert_eq!(pane.live_resume.as_deref(), Some("[0,10,[]]"));
        pane.invalidate();
        assert!(pane.live_resume.is_none());
        assert!(pane.picture.is_none() && pane.live.is_none() && pane.rendered_request.is_none());
        assert_eq!(inputs.into_iter().count(), 2);
    }

    #[test]
    fn long_html_scroll_and_anchor_cross_page_boundaries() {
        let mut pane = ready_page();
        pane.page_count = 3;
        pane.picture.as_mut().unwrap().pages = 3;
        pane.jump_to(21_100);
        assert_eq!((pane.page, pane.scroll), (3, 1100));
        assert!(pane.picture.is_none());

        pane.picture = ready_page().picture.take();
        pane.picture.as_mut().unwrap().pages = 3;
        pane.scroll = 0;
        pane.scroll_by(-30);
        assert_eq!(pane.page, 2);
        assert!(pane.picture.is_none());
        pane.picture = ready_page().picture.take();
        pane.picture.as_mut().unwrap().pages = 3;
        pane.scroll = pane.max_scroll();
        pane.scroll_by(30);
        assert_eq!((pane.page, pane.scroll), (3, 0));
    }

    #[test]
    fn drag_keeps_one_small_frame_and_only_runs_the_final_size_once() {
        let mut pane = ready_page();
        let frame = pane.picture.as_ref().unwrap().rgba.clone();
        let now = Instant::now();
        for i in 1..=100 {
            pane.queue_render(
                (800 + i, 480, 1),
                now + Duration::from_millis(u64::from(i) * 140),
            );
            assert!(pane.snapshot.is_none());
            assert!(Arc::ptr_eq(&frame, &pane.picture.as_ref().unwrap().rgba));
        }
        let last = now + Duration::from_secs(14);
        // A repaint without a geometry change must not extend the wait.
        pane.queue_render((900, 480, 1), last + Duration::from_millis(149));
        assert_eq!(pane.take_resize(last + Duration::from_millis(149)), None);
        assert_eq!(pane.take_resize(last + RESIZE_DELAY), Some((900, 480, 1)));
        assert_eq!(pane.take_resize(last + RESIZE_DELAY), None);
        assert_eq!(pane.scroll, 120);
    }

    #[test]
    fn restoring_geometry_cancels_pending_and_running_reflows() {
        let mut pane = ready_page();
        pane.request(720, 480);
        assert!(pane.resize.is_some());
        pane.request(800, 480);
        assert!(pane.resize.is_none() && pane.snapshot.is_none());
        let (send, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        pane.snapshot = Some(Snapshot {
            request: (720, 480, 1),
            rx,
            cancel: cancel.clone(),
        });
        pane.request(800, 480);
        assert!(cancel.load(Ordering::Acquire));
        assert!(send.send(Err("late failure".into())).is_err());
        assert!(!pane.tick());
        assert!(pane.error.is_none() && pane.picture.is_some());
        assert_eq!(pane.scroll, 120);
    }

    #[test]
    fn resizing_drops_large_frames_and_hiding_stops_any_pending_reflow() {
        let mut pane = ready_page();
        let p = pane.picture.as_mut().unwrap();
        p.height = 1400;
        p.rgba = Arc::new(vec![0; 800 * 1400 * 4]);
        pane.request(700, 480);
        assert!(pane.picture.is_none() && pane.rendered_request.is_none());
        assert!(pane.resize.is_some() && pane.snapshot.is_none());
        pane.set_preview_visible(false);
        assert!(pane.resize.is_none());
        let mut pane = ready_page();
        pane.request(720, 480);
        pane.set_preview_visible(false);
        assert!(pane.resize.is_none() && pane.picture.is_some());
        let (send, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        pane.snapshot = Some(Snapshot {
            request: (720, 480, 1),
            rx,
            cancel: cancel.clone(),
        });
        pane.set_preview_visible(false);
        assert!(cancel.load(Ordering::Acquire) && pane.picture.is_some());
        assert!(send.send(Err("late error".into())).is_err());
    }

    #[test]
    fn lock_and_failed_reflow_each_clear_the_retained_frame() {
        let mut pane = ready_page();
        pane.queue_render((600, 480, 1), Instant::now() - RESIZE_DELAY);
        pane.mail_generation = Some(u64::MAX);
        assert!(pane.tick());
        assert!(pane.picture.is_none() && pane.resize.is_none() && pane.snapshot.is_none());
        assert!(pane.data.is_none() && pane.error.is_some());

        let mut pane = ready_page();
        let (send, rx) = mpsc::channel();
        pane.snapshot = Some(Snapshot {
            request: (600, 480, 1),
            rx,
            cancel: Arc::default(),
        });
        send.send(Err("failed".into())).unwrap();
        assert!(pane.tick());
        assert!(pane.picture.is_none() && pane.rendered_request.is_none());
        assert_eq!(pane.error.as_deref(), Some("failed"));
        pane.handle_key(KeyCode::F(5).into(), &mut Ctx::new());
        assert!(pane.error.is_none() && pane.resize.is_none());
    }

    #[test]
    fn pdf_height_only_resize_keeps_the_same_render() {
        let mut pane = RichPane::html("test".into(), String::new());
        pane.kind = Kind::Pdf;
        pane.rendered_request = Some((800, 64, 1));
        pane.picture = Some(Picture {
            resume: None,
            anchors: Default::default(),
            links: Vec::new(),
            width: 1,
            height: 1,
            pages: 1,
            rgba: Arc::new(vec![0; 4]),
        });
        pane.request(800, 300);
        pane.request(800, 600);
        assert!(pane.snapshot.is_none() && pane.picture.is_some());
    }
    #[test]
    fn memo_anchors_cross_pages_without_exposing_file_or_mail_controls() {
        let mut pane = ready_page();
        pane.memo = true;
        pane.has_https_images = true;
        assert!(!pane.can_load_images());
        let frame = pane.picture.as_mut().unwrap();
        frame.pages = 3;
        frame.links.push(Link {
            href: "#last".into(),
            x: 1,
            y: 1,
            w: 10,
            h: 20,
            anchor: Some(21100),
        });
        let mut ctx = Ctx::new();
        pane.handle_key(KeyCode::Tab.into(), &mut ctx);
        assert_eq!(pane.selected_href(), Some("#last"));
        pane.handle_key(KeyCode::Enter.into(), &mut ctx);
        assert_eq!((pane.page, pane.scroll), (3, 1100));
        assert!(pane.selected_href().is_none());
        assert!(ctx.take_requests().is_empty());
    }
}
