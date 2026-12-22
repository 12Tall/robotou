//! A focused full-screen image preview. Only a bounded worker reads or decodes images.
mod badge;
pub(crate) mod graphics;
mod web;
use crate::{app::App, remote_file_ops::FileWebPreviewPermit};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use graphics::{Display, Paint, Placement, Protocol};
use image::RgbImage;
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::{Clear, Paragraph},
    Frame,
};
use robotou_core::{i18n::tr, scoped_fs::ScopedPath, t};
use robotou_server::pixels::{self, Shape, View};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    mpsc::{self, Receiver, SyncSender},
    Arc,
};

pub(crate) fn next_image_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
static JOBS: AtomicUsize = AtomicUsize::new(0);
struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        JOBS.fetch_sub(1, Ordering::Relaxed);
    }
}

enum Source {
    Web(Box<web::Page>),
    Local(super::hosts::ReadFile),
    Remote(FileWebPreviewPermit, ScopedPath),
}
struct Ready {
    page: Option<web::Info>,
    id: u64,
    shape: Shape,
    cells: Option<RgbImage>,
    data: Arc<str>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct Request {
    view: View,
    display: Display,
    revision: u64,
}
type Job = (u64, Request, Option<web::Action>);
type Response = (u64, Result<Ready, String>);
pub(crate) struct Viewer {
    generation: u64,
    name: String,
    tx: SyncSender<Job>,
    rx: Receiver<Response>,
    current: Arc<AtomicU64>,
    active: Option<FileWebPreviewPermit>,
    requested: Option<Request>,
    ready: Option<Ready>,
    error: Option<String>,
    view: View,
    revision: u64,
    drag: Option<(u16, u16)>,
    dragged: bool,
    action: Option<web::Action>,
    action_pending: bool,
    editing: Option<zeroize::Zeroizing<String>>,
    screen: Rect,
    display: Display,
}

fn load(
    source: &mut Source,
    action: Option<web::Action>,
    cache: &mut Option<RgbImage>,
    view: View,
    cancel: &dyn Fn() -> bool,
    version: &mut Option<robotou_remote::Version>,
    previous: &mut Option<pixels::Previous>,
) -> Result<pixels::Frame, String> {
    let bad = || t!("Cannot decode this image or it exceeds the preview limit.");
    if cache.is_none() {
        let bytes = match source {
            Source::Web(page) => page.capture(action, cancel)?,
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
                let read = permit.read(path, super::FILE_LIMIT)?;
                if version.is_some_and(|old| old != read.version) {
                    *previous = None;
                    return Err(t!("Image changed. Press F5 to reload."));
                }
                read.bytes
            }
        };
        if cancel() {
            return Err(String::new());
        }
        *cache = Some(pixels::decode(&bytes).map_err(|_| bad())?);
    }
    pixels::render(cache.as_ref().unwrap(), view).map_err(|_| bad())
}

fn worker(mut source: Source, rx: Receiver<Job>, tx: SyncSender<Response>, latest: Arc<AtomicU64>) {
    let mut cache = None;
    let mut version = None;
    let mut previous = None;
    let mut revision = 0;
    while let Ok((id, request, action)) = rx.recv() {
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
        let _slot = Slot;
        if request.revision != revision {
            revision = request.revision;
            cache = None;
            version = None;
            previous = None;
        }
        let result = (|| {
            let frame = load(
                &mut source,
                action,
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
            let cells = (protocol == Protocol::Text).then_some(frame.rgb);
            Ok(Ready {
                page: match &source {
                    Source::Web(page) => page.info.clone(),
                    _ => None,
                },
                id,
                shape: frame.shape,
                cells,
                data,
            })
        })();
        if !cancel() && tx.send((id, result)).is_err() {
            break;
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.current.store(0, Ordering::Release);
    }
}
impl App {
    pub(crate) fn preview_image(&mut self, args: &[String]) -> Result<(), String> {
        let (path, _) = self.selected_preview_path(args)?;
        if !robotou_core::links::terminal_image(&path) {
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
                self.issue_file_web_preview_permit(generation, &path)?;
            let scoped = ScopedPath::parse(std::path::Path::new(relative.as_str()), platform)
                .map_err(|_| t!("Cannot read this file for window preview."))?;
            Source::Remote(permit, scoped)
        } else {
            Source::Local(self.preview_window_reader(&path)?)
        };
        self.inline_image = Some(Box::new(Viewer::new(
            source,
            name,
            self.workspace_generation,
        )?));
        Ok(())
    }
    pub(crate) fn poll_inline_image(&mut self) -> bool {
        let Some(viewer) = self.inline_image.as_mut() else {
            return false;
        };
        if !matches!(self.mode, crate::modes::Mode::Normal)
            || viewer.generation != self.workspace_generation
            || viewer.active.as_ref().is_some_and(|p| !p.active())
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
        if let crate::modes::Mode::Quark(state) = &self.mode {
            if self.inline_image.is_none() {
                return state.login_paint(Rect::new(0, 0, w, h), self.image_display);
            }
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

// With NO_COLOR the terminal strips both colors from a half-block. Map the
// two samples to a single luminance so the image still has visible detail.
fn shade(top: [u8; 3], bottom: [u8; 3]) -> char {
    let luma = |[r, g, b]: [u8; 3]| 3 * u16::from(r) + 6 * u16::from(g) + u16::from(b);
    let index = (luma(top) + luma(bottom)) / 512;
    [' ', '.', ':', '-', '=', '+', '*', '#', '%', '@'][usize::from(index)]
}

impl Viewer {
    fn new(source: Source, name: String, generation: u64) -> Result<Self, String> {
        let active = match &source {
            Source::Remote(permit, _) => Some(permit.clone()),
            _ => None,
        };
        let (tx, requests) = mpsc::sync_channel(1);
        let (responses, rx) = mpsc::sync_channel(1);
        let current = Arc::new(AtomicU64::new(0));
        let latest = current.clone();
        std::thread::Builder::new()
            .name("image-preview".into())
            .spawn(move || worker(source, requests, responses, latest))
            .map_err(|_| t!("Cannot start image preview."))?;
        Ok(Self {
            generation,
            name,
            tx,
            rx,
            current,
            active,
            requested: None,
            ready: None,
            error: None,
            view: View::default(),
            revision: 0,
            drag: None,
            dragged: false,
            action: None,
            action_pending: false,
            editing: None,
            screen: Rect::default(),
            display: Display::default(),
        })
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
        if self.action_pending
            || self.requested == Some(request)
            || self.body().is_empty()
            || self.screen.width < 4
        {
            return;
        }
        let id = next_image_id();
        self.current.store(id, Ordering::Release);
        self.error = None;
        let interactive = self.action.is_some();
        match self.tx.try_send((id, request, self.action.take())) {
            Ok(()) => {
                self.requested = Some(request);
                self.action_pending = interactive;
            }
            Err(mpsc::TrySendError::Full((_, _, action))) => {
                self.action = action;
                self.requested = None;
            }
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
        let (id, result) = match self.rx.try_recv() {
            Ok(x) => x,
            Err(mpsc::TryRecvError::Disconnected) if self.error.is_none() => {
                self.error = Some(t!("Cannot start image preview."));
                return true;
            }
            _ => return false,
        };
        if id != self.current.load(Ordering::Acquire) {
            return false;
        }
        self.action_pending = false;
        match result {
            Ok(ready) => {
                if let Some(page) = &ready.page {
                    self.name = page.origin.clone();
                }
                if self
                    .requested
                    .is_none_or(|req| req.view != self.view || req.display != self.display)
                {
                    self.submit();
                    return true;
                }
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
        if area != self.screen || self.display != display {
            self.ready = None;
            self.screen = area;
            self.display = display;
            self.requested = None;
            (self.view.width, self.view.height) = display.pixels(self.body());
        }
        if area.height < 3 || area.width < 4 {
            frame.render_widget(Paragraph::new("Esc"), area);
            return;
        }
        self.submit();
        let body = self.body();
        let mut state = tr("Loading image…").to_string();
        if let Some(r) = &self.ready {
            let s = r.shape;
            state = format!(
                "{}×{}  {:.1}%  {}",
                s.source.0,
                s.source.1,
                s.scale as f64 / 10.,
                display.name()
            );
            if let Some(page) = &r.page {
                if !page.interactive {
                    state.push_str(tr(" · Static snapshot"));
                }
                if page.clipped {
                    state.push_str(tr(" · Page clipped"));
                }
            }
            if let Some(rgb) = &r.cells {
                let x = (body.width - rgb.width() as u16) / 2;
                let y = body.y + (body.height - (rgb.height() as u16).div_ceil(2)) / 2;
                let color = |i, j| {
                    let [r, g, b] = rgb[(i, j)].0;
                    Color::Rgb(r, g, b)
                };
                let mono = crossterm::style::Colored::ansi_color_disabled_memoized();
                for j in (0..rgb.height()).step_by(2) {
                    for i in 0..rgb.width() {
                        let cell = &mut frame.buffer_mut()[(x + i as u16, y + (j / 2) as u16)];
                        if mono {
                            let bottom = (j + 1).min(rgb.height() - 1);
                            cell.set_char(shade(rgb[(i, j)].0, rgb[(i, bottom)].0));
                            continue;
                        }
                        let bg = if j + 1 < rgb.height() {
                            color(i, j + 1)
                        } else {
                            Color::Reset
                        };
                        cell.set_char('▀').set_fg(color(i, j)).set_bg(bg);
                    }
                }
            }
        }
        if let Some(message) = &self.error {
            frame.render_widget(
                Paragraph::new(message.as_str()).wrap(ratatui::widgets::Wrap { trim: false }),
                body,
            );
            state = tr("Image preview failed").into();
        }
        let title = format!(" {state}  {}", self.name);
        frame.render_widget(
            Paragraph::new(title).style(Style::default().fg(Color::Black).bg(Color::Cyan)),
            Rect::new(0, 0, area.width, 1),
        );
        let mut hint = self
            .buttons()
            .into_iter()
            .map(|(label, _)| label)
            .collect::<Vec<_>>()
            .join("  ");
        if let Some(edit) = &self.editing {
            hint.push_str(&format!(
                "  {} {}",
                tr("Replace field · characters"),
                edit.chars().count()
            ));
        }
        frame.render_widget(
            Paragraph::new(hint),
            Rect::new(0, area.height - 1, area.width, 1),
        );
    }
    fn buttons(&self) -> Vec<(&'static str, KeyCode)> {
        if self.editing.is_some() {
            return vec![
                (tr("Esc Cancel"), KeyCode::Esc),
                (tr("Enter Apply"), KeyCode::Enter),
            ];
        }
        let mut buttons = vec![
            (tr("Esc Close"), KeyCode::Esc),
            (tr("F Fit"), KeyCode::Char('f')),
        ];
        if let Some(page) = self.interactive() {
            if page.editable {
                buttons.insert(0, (tr("F2 Edit field"), KeyCode::F(2)));
            }
            buttons.push((tr("Backspace Back"), KeyCode::Backspace));
            buttons.push((tr("R Capture"), KeyCode::Char('r')));
        }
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
        if self.editing.is_some() {
            self.edit_key(key);
            return false;
        }
        if self.action_pending || self.action.is_some() {
            return matches!(key.code, KeyCode::Esc | KeyCode::Char('q'));
        }
        match key.code {
            KeyCode::F(2) if self.interactive().is_some_and(|p| p.editable) => {
                self.editing = Some(Default::default())
            }
            KeyCode::Char('r' | 'R') if self.interactive().is_some() => {
                self.act(web::Action::Refresh)
            }
            KeyCode::Backspace if self.interactive().is_some() => self.act(web::Action::Back),
            KeyCode::Esc | KeyCode::Char('q') => return true,
            KeyCode::Char('f' | 'F' | '0') => {
                self.view.zoom = 0;
                self.view.center = None;
            }
            KeyCode::Char('1') if self.display.protocol != Protocol::Text => self.view.zoom = 1000,
            KeyCode::Char('+' | '=') => self.zoom(true),
            KeyCode::Char('-') => self.zoom(false),
            KeyCode::PageUp => self.pan(0, -(self.view.height as i32)),
            KeyCode::PageDown => self.pan(0, self.view.height as i32),
            KeyCode::Home => self.pan(0, i32::MIN),
            KeyCode::End => self.pan(0, i32::MAX),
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
        if self.action_pending || self.action.is_some() {
            return matches!(event.kind, MouseEventKind::Down(MouseButton::Right));
        }
        if self.editing.is_some() && event.row != self.screen.height.saturating_sub(1) {
            return false;
        }
        match event.kind {
            MouseEventKind::ScrollUp => self.zoom(true),
            MouseEventKind::ScrollDown => self.zoom(false),
            MouseEventKind::Down(MouseButton::Right) => return true,
            MouseEventKind::Down(MouseButton::Left)
                if event.row == self.screen.height.saturating_sub(1) =>
            {
                let mut x = 0;
                for (label, code) in self.buttons() {
                    x += unicode_width::UnicodeWidthStr::width(label) as u16 + 2;
                    if event.column < x {
                        return self.key(code.into());
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.dragged = false;
                self.drag = Some((event.column, event.row));
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.dragged = true;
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
            MouseEventKind::Up(MouseButton::Left) => {
                if self.drag.take() == Some((event.column, event.row)) && !self.dragged {
                    self.click(event.column, event.row);
                }
            }
            MouseEventKind::Up(_) => self.drag = None,
            _ => {}
        }
        false
    }
}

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
        for (key, y) in [
            (KeyCode::Home, 0),
            (KeyCode::PageDown, 160),
            (KeyCode::PageUp, 0),
            (KeyCode::End, 160),
        ] {
            v.key(key.into());
            assert_eq!(v.view.shape((640, 320)).unwrap().origin, (320, y));
        }
        v.key(KeyCode::F(5).into());
        term.draw(|f| v.render(f, Display::default())).unwrap();
        wait(&mut v);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert!(v.paint().is_none());
        term.draw(|f| v.render(f, Display::default())).unwrap();
        let cell = term.backend().buffer()[(20, 6)].symbol();
        if crossterm::style::Colored::ansi_color_disabled_memoized() {
            let rgb = v.ready.as_ref().unwrap().cells.as_ref().unwrap();
            assert_eq!(cell, shade(rgb[(20, 10)].0, rgb[(20, 11)].0).to_string());
        } else {
            assert_eq!(cell, "▀");
        }
        assert!(v.key(KeyCode::Esc.into()));
        let cancel = v.current.clone();
        drop(v);
        assert_eq!(cancel.load(Ordering::Acquire), 0);
    }

    #[test]
    fn terminal_image_monochrome_distinguishes_light_and_dark() {
        assert_eq!(shade([0; 3], [0; 3]), ' ');
        assert_eq!(shade([255; 3], [255; 3]), '@');
        assert_eq!(shade([255; 3], [0; 3]), '=');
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
