//! A focused full-screen image preview. Only a bounded worker reads or decodes images.
mod badge;
pub(crate) mod graphics;
use crate::{app::App, remote_file_ops::FileWebPreviewPermit};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use graphics::{Display, Paint, Placement, Protocol};
use image::RgbImage;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    widgets::{Clear, Paragraph, Widget},
    Frame,
};
use robotou_core::{i18n::tr, scoped_fs::ScopedPath, t};
use robotou_server::pixels::{self, Shape, View};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    mpsc::{self, Receiver, SyncSender},
    Arc,
};

static NEXT: AtomicU64 = AtomicU64::new(1);
static JOBS: AtomicUsize = AtomicUsize::new(0);
struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        JOBS.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
enum Source {
    Local(super::hosts::ReadFile),
    Remote(FileWebPreviewPermit, ScopedPath),
    Draft(Arc<DraftImage>),
}

/// A reference belongs to the checked local copy, never the host's latest bytes.
struct DraftImage {
    path: std::path::PathBuf,
    len: u64,
    modified: Option<u128>,
    permit: Option<FileWebPreviewPermit>,
}

impl DraftImage {
    fn check(&self) -> Result<(), String> {
        if self.permit.as_ref().is_some_and(|permit| !permit.active()) {
            return Err(t!("Image access expired. Reopen the file."));
        }
        let valid = self.path.canonicalize().is_ok_and(|p| p == self.path)
            && self.path.metadata().is_ok_and(|meta| {
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos());
                meta.is_file() && meta.len() == self.len && modified == self.modified
            });
        if !valid {
            return Err(t!("Image changed. Remove the reference and add it again."));
        }
        Ok(())
    }

    fn read(&self) -> Result<Vec<u8>, String> {
        self.check()?;
        let bytes = super::hosts::read_limited(&self.path, pixels::MAX_SOURCE)
            .map_err(|_| t!("Cannot read the image within the preview limit."))?;
        self.check()?;
        Ok(bytes)
    }
}
struct Ready {
    id: u64,
    shape: Shape,
    cells: Option<RgbImage>,
    #[cfg(feature = "desktop")]
    rgb: Option<Arc<Vec<u8>>>,
    data: Arc<str>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct Request {
    view: View,
    display: Display,
    revision: u64,
}
type Response = (u64, Result<Ready, String>);
struct Worker {
    tx: SyncSender<(u64, Request)>,
    rx: Receiver<Response>,
    current: Arc<AtomicU64>,
}
impl Worker {
    fn start(source: Source) -> Result<Self, String> {
        let (tx, requests) = mpsc::sync_channel(1);
        let (responses, rx) = mpsc::sync_channel(1);
        let current = Arc::new(AtomicU64::new(0));
        let latest = current.clone();
        std::thread::Builder::new()
            .name("image-preview".into())
            .spawn(move || worker(source, requests, responses, latest))
            .map_err(|_| t!("Cannot start image preview."))?;
        Ok(Self { tx, rx, current })
    }
}
pub(crate) struct Viewer {
    generation: u64,
    name: String,
    source: Source,
    worker: Option<Worker>,
    requested: Option<Request>,
    ready: Option<Ready>,
    error: Option<String>,
    view: View,
    revision: u64,
    drag: Option<(u16, u16)>,
    screen: Rect,
    display: Display,
}

fn load(
    source: &Source,
    cache: &mut Option<RgbImage>,
    view: View,
    cancel: &dyn Fn() -> bool,
    version: &mut Option<robotou_remote::Version>,
    previous: &mut Option<pixels::Previous>,
) -> Result<pixels::Frame, String> {
    let bad = || t!("Cannot decode this image or it exceeds the preview limit.");
    if cache.is_none() {
        let bytes = match source {
            Source::Draft(image) => image.read()?,
            Source::Local(read) => read(pixels::MAX_SOURCE)
                .map_err(|_| t!("Cannot read the image within the preview limit."))?,
            Source::Remote(permit, path) => {
                if let Some((frame, v)) =
                    permit.image_frame(path, view, previous.as_ref(), cancel)?
                {
                    if version.is_some_and(|old| old != v) {
                        *previous = None;
                        return Err(t!("Image changed. Press F5 to reload."));
                    }
                    *version = Some(v);
                    *previous = (view.zoom != 0 && !cancel()).then(|| pixels::Previous {
                        base: pixels::Base {
                            view,
                            version: robotou_server::proto::FileVersion {
                                size: v.size,
                                hash: v.hash,
                                mtime: v.mtime,
                            },
                        },
                        rgb: frame.rgb.clone(),
                    });
                    return Ok(frame);
                }
                permit.read(path, super::FILE_LIMIT)?.bytes
            }
        };
        if cancel() {
            return Err(String::new());
        }
        *cache = Some(pixels::decode(&bytes).map_err(|_| bad())?);
    }
    pixels::render(cache.as_ref().unwrap(), view).map_err(|_| bad())
}

fn worker(
    source: Source,
    rx: Receiver<(u64, Request)>,
    tx: SyncSender<Response>,
    latest: Arc<AtomicU64>,
) {
    let mut cache = None;
    let mut version = None;
    let mut previous = None;
    let mut revision = 0;
    while let Ok((id, request)) = rx.recv() {
        let cancel = || latest.load(Ordering::Acquire) != id;
        if cancel() {
            continue;
        }
        let Ok(_) = JOBS.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            (v < 2).then_some(v + 1)
        }) else {
            let _ = tx.send((id, Err(t!("Image preview busy. Press F5 to retry."))));
            continue;
        };
        let slot = Slot;
        if request.revision != revision {
            revision = request.revision;
            cache = None;
            version = None;
            previous = None;
        }
        let result = (|| {
            let frame = load(
                &source,
                &mut cache,
                request.view,
                &cancel,
                &mut version,
                &mut previous,
            )?;
            if cancel() {
                return Err(String::new());
            }
            let protocol = request.display.protocol;
            let data = graphics::encode(protocol, &frame.rgb)
                .map_err(|_| t!("Cannot encode image for this terminal."))?;
            let mut cells = data.is_empty().then_some(frame.rgb);
            #[cfg(feature = "desktop")]
            let rgb = if protocol == Protocol::Desktop {
                cells.take().map(|rgb| Arc::new(rgb.into_raw()))
            } else {
                None
            };
            Ok(Ready {
                id,
                shape: frame.shape,
                cells: cells.take(),
                #[cfg(feature = "desktop")]
                rgb,
                data,
            })
        })();
        // A hidden tab can stop polling. Do not hold a shared decode slot
        // while waiting for the previous response to be consumed.
        drop(slot);
        if !cancel() && tx.send((id, result)).is_err() {
            break;
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.current.store(0, Ordering::Release);
    }
}
impl App {
    pub(crate) fn preview_image(&mut self, args: &[String]) -> Result<(), String> {
        let (path, _) = self.selected_preview_path(args)?;
        self.inline_image = Some(Box::new(self.make_image_viewer(&path)?));
        Ok(())
    }
    fn make_image_viewer(&mut self, path: &std::path::Path) -> Result<Viewer, String> {
        if !robotou_core::links::terminal_image(path)
            && !(robotou_core::graphics::cell_size().is_some()
                && robotou_core::links::preview_image_mime(path).is_some())
        {
            return Err(t!("Select a PNG, JPEG or GIF image."));
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let source = if self.remote.workspace.is_some() {
            let generation = self.file_web.issue_document().id.0;
            let (permit, relative, platform) =
                self.issue_file_web_preview_permit(generation, path)?;
            let scoped = ScopedPath::parse(std::path::Path::new(relative.as_str()), platform)
                .map_err(|_| t!("Cannot read this file for window preview."))?;
            Source::Remote(permit, scoped)
        } else {
            Source::Local(self.preview_window_reader(path)?)
        };
        Viewer::new(source, name, self.workspace_generation)
    }
    pub(crate) fn preview_draft_image(
        &mut self,
        path: std::path::PathBuf,
        len: u64,
        modified: Option<u128>,
    ) -> Result<(), String> {
        let permit = if self.remote.workspace.is_some() {
            let generation = self.file_web.issue_document().id.0;
            Some(self.issue_file_web_preview_permit(generation, &path)?.0)
        } else {
            None
        };
        let image = DraftImage {
            path: path.clone(),
            len,
            modified,
            permit,
        };
        image.check()?;
        #[cfg(feature = "desktop")]
        let desktop = robotou_core::graphics::cell_size().is_some();
        #[cfg(feature = "desktop")]
        if desktop && self.focus_image_tab(&path, Some((len, modified))) {
            return Ok(());
        }
        let name: String = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let name = format!("{} · {}", name, t!("Metadata only when sent"));
        let viewer = Viewer::new(
            Source::Draft(Arc::new(image)),
            name,
            self.workspace_generation,
        )?;
        #[cfg(feature = "desktop")]
        if desktop {
            self.open_in_stack(Box::new(ImagePane { viewer, path }));
            return Ok(());
        }
        self.inline_image = Some(Box::new(viewer));
        Ok(())
    }

    #[cfg(feature = "desktop")]
    fn focus_image_tab(
        &mut self,
        path: &std::path::Path,
        stamp: Option<(u64, Option<u128>)>,
    ) -> bool {
        // Live previews and draft copies can name the same file but differ in content.
        let id =
            self.ws
                .active_tab()
                .layout
                .pane_ids()
                .into_iter()
                .find(|id| {
                    let Some(pane) = self.panes.get(id).and_then(|p| {
                        (p.as_ref() as &dyn std::any::Any).downcast_ref::<ImagePane>()
                    }) else {
                        return false;
                    };
                    let current = match &pane.viewer.source {
                        Source::Draft(image) => Some((image.len, image.modified)),
                        _ => None,
                    };
                    pane.path == path && stamp == current && !pane.viewer.revoked()
                });
        if let Some(id) = id {
            self.focus_pane(id);
        }
        id.is_some()
    }

    #[cfg(feature = "desktop")]
    pub(super) fn open_image_tab(&mut self, path: std::path::PathBuf) -> Result<(), String> {
        if self
            .preview_editor_mut(self.focused_id())?
            .select_preview(&path)
        {
            return Ok(());
        }
        let viewer = self.make_image_viewer(&path)?;
        self.preview_editor_mut(self.focused_id())?
            .show_preview(path.clone(), Box::new(ImagePane { viewer, path }));
        Ok(())
    }
    pub(crate) fn poll_inline_image(&mut self) -> bool {
        let Some(viewer) = self.inline_image.as_mut() else {
            return false;
        };
        if !matches!(self.mode, crate::modes::Mode::Normal)
            || viewer.generation != self.workspace_generation
            || viewer.revoked()
        {
            self.inline_image = None;
            return true;
        }
        viewer.poll()
    }
    pub(crate) fn image_paint(&self, w: u16, h: u16) -> Option<Paint> {
        #[cfg(any(target_os = "linux", windows))]
        if self.desk.away() {
            return None;
        }
        let Some(viewer) = self.inline_image.as_ref() else {
            return badge::paint(self, Rect::new(0, 0, w, h));
        };
        if viewer.screen != Rect::new(0, 0, w, h) || viewer.display != self.image_display {
            return None;
        }
        viewer.paint()
    }
}

impl Viewer {
    fn new(source: Source, name: String, generation: u64) -> Result<Self, String> {
        let worker = Worker::start(source.clone())?;
        Ok(Self {
            generation,
            name,
            source,
            worker: Some(worker),
            requested: None,
            ready: None,
            error: None,
            view: View::default(),
            revision: 0,
            drag: None,
            screen: Rect::default(),
            display: Display::default(),
        })
    }
    fn revoked(&self) -> bool {
        match &self.source {
            Source::Remote(permit, _) => !permit.active(),
            Source::Draft(image) => image.permit.as_ref().is_some_and(|permit| !permit.active()),
            Source::Local(_) => false,
        }
    }
    fn body(&self) -> Rect {
        Rect::new(
            0,
            1,
            self.screen.width,
            self.screen.height.saturating_sub(2),
        )
    }
    fn submit(&mut self) {
        let request = Request {
            view: self.view,
            display: self.display,
            revision: self.revision,
        };
        if self.requested == Some(request) || self.body().is_empty() || self.screen.width < 4 {
            return;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if self.worker.is_none() {
            match Worker::start(self.source.clone()) {
                Ok(worker) => self.worker = Some(worker),
                Err(message) => {
                    self.error = Some(message);
                    self.requested = Some(request);
                    return;
                }
            }
        }
        let worker = self.worker.as_ref().unwrap();
        worker.current.store(id, Ordering::Release);
        self.error = None;
        match worker.tx.try_send((id, request)) {
            Ok(()) => self.requested = Some(request),
            Err(mpsc::TrySendError::Full(_)) => self.requested = None,
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.error = Some(t!("Cannot start image preview."));
                self.requested = Some(request);
            }
        }
    }
    fn poll(&mut self) -> bool {
        if self.requested.is_none() && !self.screen.is_empty() {
            self.submit();
        }
        let Some(worker) = &self.worker else {
            return false;
        };
        let (id, result) = match worker.rx.try_recv() {
            Ok(x) => x,
            Err(mpsc::TryRecvError::Disconnected) if self.error.is_none() => {
                self.error = Some(t!("Cannot start image preview."));
                return true;
            }
            _ => return false,
        };
        if id != worker.current.load(Ordering::Acquire) {
            return false;
        }
        match result {
            Ok(ready) => {
                self.ready = Some(ready);
                self.error = None;
            }
            Err(err) => {
                self.ready = None;
                self.error = Some(err);
            }
        }
        true
    }
    #[cfg(feature = "desktop")]
    pub(crate) fn desktop_image(&self) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        let r = self.ready.as_ref()?;
        let (w, h) = r.shape.size;
        Some((w, h, r.rgb.clone()?))
    }
    fn paint(&self) -> Option<Paint> {
        let ready = self.ready.as_ref()?;
        if self.display.protocol == Protocol::Text || ready.data.is_empty() {
            return None;
        }
        let (width, height) = ready.shape.size;
        let (cw, ch) = self.display.cell;
        let cols = width.div_ceil(u32::from(cw).max(1)) as u16;
        let rows = height.div_ceil(u32::from(ch).max(1)) as u16;
        let area = self.body();
        if cols > area.width || rows > area.height {
            return None;
        }
        let placement = Placement {
            id: ready.id,
            protocol: self.display.protocol,
            x: (area.width - cols) / 2,
            y: 1 + (area.height - rows) / 2,
            cols,
            rows,
            width,
            height,
        };
        Some(Paint {
            placement,
            data: ready.data.clone(),
        })
    }
    pub fn render(&mut self, frame: &mut Frame, display: Display) {
        let area = frame.area();
        frame.render_widget(Clear, area);
        self.draw(area, frame.buffer_mut(), display, false);
    }
    fn draw(&mut self, area: Rect, buf: &mut Buffer, display: Display, tab: bool) {
        let screen = Rect::new(0, 0, area.width, area.height);
        if screen != self.screen || self.display != display {
            if let Some(worker) = &self.worker {
                worker.current.store(0, Ordering::Release);
            }
            self.ready = None;
            self.screen = screen;
            self.display = display;
            self.requested = None;
            (self.view.width, self.view.height) = display.pixels(self.body());
        }
        if area.height < 3 || area.width < 4 {
            Paragraph::new("Esc").render(area, buf);
            return;
        }
        self.submit();
        let mut body = self.body();
        body.x = area.x;
        body.y += area.y;
        let mut state = tr("Loading image…").to_string();
        if let Some(r) = &self.ready {
            let s = r.shape;
            state = format!(
                "{}×{}  {:.1}%",
                s.source.0,
                s.source.1,
                s.scale as f64 / 10.,
            );
            if !tab {
                state.push_str(&format!("  {}", display.name()));
            }
            if let Some(rgb) = r
                .cells
                .as_ref()
                .filter(|_| display.protocol == Protocol::Text)
            {
                let x = body.x + (body.width - rgb.width() as u16) / 2;
                let y = body.y + (body.height - (rgb.height() as u16).div_ceil(2)) / 2;
                let color = |i, j| {
                    let [r, g, b] = rgb[(i, j)].0;
                    Color::Rgb(r, g, b)
                };
                for j in (0..rgb.height()).step_by(2) {
                    for i in 0..rgb.width() {
                        let bg = if j + 1 < rgb.height() {
                            color(i, j + 1)
                        } else {
                            Color::Reset
                        };
                        buf[(x + i as u16, y + (j / 2) as u16)]
                            .set_char('▀')
                            .set_fg(color(i, j))
                            .set_bg(bg);
                    }
                }
            }
        }
        if let Some(message) = &self.error {
            Paragraph::new(message.as_str())
                .wrap(ratatui::widgets::Wrap { trim: false })
                .render(body, buf);
            state = tr("Image preview failed").into();
        }
        let (title, style) = if tab {
            (
                format!(" {state}"),
                Style::default()
                    .fg(Color::LightCyan)
                    .bg(Color::Rgb(32, 53, 72)),
            )
        } else {
            (
                format!(" {state}  {}", self.name),
                Style::default().fg(Color::Black).bg(Color::Cyan),
            )
        };
        Paragraph::new(title)
            .style(style)
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        for (range, label, _) in self.visible_buttons() {
            buf.set_string(
                area.x + range.start,
                area.bottom() - 1,
                label,
                if tab { style } else { Style::default() },
            );
        }
    }
    fn visible_buttons(
        &self,
    ) -> impl Iterator<Item = (std::ops::Range<u16>, &'static str, KeyCode)> {
        let width = self.screen.width;
        self.buttons().into_iter().scan(0, move |x, (label, code)| {
            let end = *x + unicode_width::UnicodeWidthStr::width(label) as u16;
            let range = *x..end;
            *x = end + 2;
            (end <= width).then_some((range, label, code))
        })
    }
    fn buttons(&self) -> Vec<(&'static str, KeyCode)> {
        let mut buttons = vec![
            (tr("Esc Close"), KeyCode::Esc),
            (tr("F Fit"), KeyCode::Char('f')),
        ];
        if self.display.protocol != Protocol::Text {
            buttons.push((tr("1 Actual"), KeyCode::Char('1')));
        }
        buttons.extend([
            ("-", KeyCode::Char('-')),
            ("+", KeyCode::Char('+')),
            ("←", KeyCode::Left),
            ("↑", KeyCode::Up),
            ("↓", KeyCode::Down),
            ("→", KeyCode::Right),
            (tr("F5 Reload"), KeyCode::F(5)),
        ]);
        buttons
    }
    fn pan(&mut self, dx: i32, dy: i32) {
        let Some(r) = &self.ready else {
            return;
        };
        let mut view = self.view;
        if view.zoom == 0 {
            return;
        }
        let Ok(s) = view.shape(r.shape.source) else {
            return;
        };
        let axis = |origin: u32, crop: u32, delta: i32, total: u32| {
            let delta = (i64::from(delta) * 1000 / i64::from(s.scale)).clamp(-32768, 32768) as i32;
            origin.saturating_add_signed(delta).min(total - crop) + crop / 2
        };
        view.center = Some((
            axis(s.origin.0, s.crop.0, dx, s.source.0),
            axis(s.origin.1, s.crop.1, dy, s.source.1),
        ));
        self.view = view;
    }
    fn zoom(&mut self, inward: bool) {
        let base = if self.view.zoom == 0 {
            self.ready.as_ref().map_or(1000, |r| r.shape.scale)
        } else {
            self.view.zoom
        };
        self.view.zoom = if inward {
            (base * 3 / 2).max(base + 1)
        } else {
            base * 2 / 3
        }
        .clamp(1, 16000);
    }
    pub fn key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return true,
            KeyCode::Char('f' | 'F' | '0') => {
                self.view.zoom = 0;
                self.view.center = None;
            }
            KeyCode::Char('1') if self.display.protocol != Protocol::Text => self.view.zoom = 1000,
            KeyCode::Char('+' | '=') => self.zoom(true),
            KeyCode::Char('-') => self.zoom(false),
            KeyCode::Left => self.pan(-((self.view.width / 5).max(1) as i32), 0),
            KeyCode::Right => self.pan((self.view.width / 5).max(1) as i32, 0),
            KeyCode::Up => self.pan(0, -((self.view.height / 5).max(1) as i32)),
            KeyCode::Down => self.pan(0, (self.view.height / 5).max(1) as i32),
            KeyCode::F(5) => {
                self.revision = self.revision.wrapping_add(1);
                self.requested = None;
                self.ready = None;
                self.view.zoom = 0;
                self.view.center = None;
            }
            _ => {}
        }
        false
    }
    pub fn mouse(&mut self, event: MouseEvent) -> bool {
        match event.kind {
            MouseEventKind::ScrollUp => self.zoom(true),
            MouseEventKind::ScrollDown => self.zoom(false),
            MouseEventKind::Down(MouseButton::Right) => return true,
            MouseEventKind::Down(MouseButton::Left)
                if event.row == self.screen.height.saturating_sub(1) =>
            {
                let hit = self
                    .visible_buttons()
                    .find(|(range, _, _)| range.contains(&event.column));
                if let Some((_, _, code)) = hit {
                    return self.key(code.into());
                }
            }
            MouseEventKind::Down(MouseButton::Left) => self.drag = Some((event.column, event.row)),
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some((x, y)) = self.drag.replace((event.column, event.row)) {
                    let (cw, ch) = if self.display.protocol == Protocol::Text {
                        (1, 2)
                    } else {
                        self.display.cell
                    };
                    self.pan(
                        (i32::from(x) - i32::from(event.column)) * i32::from(cw),
                        (i32::from(y) - i32::from(event.row)) * i32::from(ch),
                    );
                }
            }
            MouseEventKind::Up(_) => self.drag = None,
            _ => {}
        }
        false
    }
}

#[cfg(feature = "desktop")]
mod workspace;
#[cfg(feature = "desktop")]
use workspace::ImagePane;
#[cfg(all(test, feature = "desktop"))]
mod workspace_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use std::time::{Duration, Instant};

    fn wait(viewer: &mut Viewer) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !viewer.poll() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(viewer.error.is_none(), "{:?}", viewer.error);
    }
    #[test]
    fn terminal_image_reloads_changes_protocol_and_ignores_stale_jobs() {
        let reads = Arc::new(AtomicUsize::new(0));
        let count = reads.clone();
        let image = RgbImage::from_fn(640, 320, |x, y| image::Rgb([x as u8, y as u8, 40]));
        let bytes = pixels::png(&image).unwrap();
        let mut v = Viewer::new(
            Source::Local(Arc::new(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Ok(bytes.clone())
            })),
            "a.png".into(),
            1,
        )
        .unwrap();
        let mut term = Terminal::new(TestBackend::new(40, 12)).unwrap();
        let caps = Display {
            protocol: Protocol::Kitty,
            cell: (8, 16),
        };
        term.draw(|f| v.render(f, caps)).unwrap();
        wait(&mut v);
        let p = v.paint().unwrap();
        assert_eq!((p.placement.width, p.placement.height), (320, 160));
        v.key(KeyCode::Char('1').into());
        term.draw(|f| v.render(f, caps)).unwrap();
        wait(&mut v);
        for _ in 0..100 {
            v.key(KeyCode::Right.into());
            term.draw(|f| v.render(f, caps)).unwrap();
        }
        wait(&mut v);
        assert_eq!(v.ready.as_ref().unwrap().shape.origin, (320, 80));
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        v.key(KeyCode::F(5).into());
        term.draw(|f| v.render(f, Display::default())).unwrap();
        wait(&mut v);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert!(v.paint().is_none());
        term.draw(|f| v.render(f, Display::default())).unwrap();
        assert_eq!(term.backend().buffer()[(20, 6)].symbol(), "▀");
        assert!(v.key(KeyCode::Esc.into()));
        let cancel = v.worker.as_ref().unwrap().current.clone();
        drop(v);
        assert_eq!(cancel.load(Ordering::Acquire), 0);
    }

    #[test]
    fn terminal_image_protocol_output_is_bounded_and_cleaned() {
        let rgb = RgbImage::from_pixel(12, 10, image::Rgb([0, 40, 255]));
        for (protocol, marker) in [
            (Protocol::Kitty, "\x1b_Ga=T"),
            (Protocol::Iterm, "\x1b]1337;File="),
            (Protocol::Sixel, "\x1bP0;1;0q"),
        ] {
            let mut layer = graphics::Layer::default();
            let mut out = Vec::new();
            let paint = Paint {
                placement: Placement {
                    id: 1,
                    protocol,
                    x: 2,
                    y: 1,
                    cols: 2,
                    rows: 1,
                    width: 12,
                    height: 10,
                },
                data: graphics::encode(protocol, &rgb).unwrap(),
            };
            layer.draw(&mut out, &paint).unwrap();
            let size = out.len();
            layer.draw(&mut out, &paint).unwrap();
            assert_eq!(out.len(), size);
            layer.clear_before(&mut out, None).unwrap();
            assert!(out.len() > size);
            assert!(String::from_utf8(out).unwrap().contains(marker));
        }
    }
}
