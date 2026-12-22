//! One read-only desktop surface per process, independent of workspace visibility.
mod draw;
mod native;
#[cfg(target_os = "linux")]
mod wayland;

use super::paint::Painter;
use crate::calendar::{desktop_month, Month};
use anyhow::Result;
use chrono::{Local, NaiveDate};
use robotou_core::i18n::{self, Lang};
use std::{
    path::PathBuf,
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};
use winit::{dpi::PhysicalSize, event::WindowEvent, event_loop::ActiveEventLoop, window::WindowId};

const WIDTH: u32 = 334;
const HEIGHT: u32 = 438;
const MARGIN: i32 = 12;

type Size = PhysicalSize<u32>;

// The caller removes reserved panels and edge margins before fitting.
// Bound the pixel allocation even if the desktop reports a bogus DPI.
fn fit_size(width: u32, height: u32, scale: f64) -> Size {
    let factor = scale
        .min(3.0)
        .min(width as f64 / WIDTH as f64)
        .min(height as f64 / HEIGHT as f64);
    Size::new(
        ((WIDTH as f64 * factor).round() as u32).max(1),
        ((HEIGHT as f64 * factor).round() as u32).max(1),
    )
}

enum Target {
    Native(Box<native::Window>),
    #[cfg(target_os = "linux")]
    Layer(Box<wayland::Layer>),
}
impl Target {
    fn new(events: &ActiveEventLoop) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use winit::platform::wayland::ActiveEventLoopExtWayland;
            if events.is_wayland() {
                return Ok(Self::Layer(Box::new(wayland::Layer::new(events)?)));
            }
        }
        Ok(Self::Native(Box::new(native::Window::new(events)?)))
    }

    fn prepare(&mut self, events: &ActiveEventLoop, check: bool) -> Result<Option<Size>> {
        match self {
            Self::Native(window) => window.prepare(events, check),
            #[cfg(target_os = "linux")]
            Self::Layer(layer) => layer.prepare(events, check),
        }
    }
    fn present(&mut self, pixels: &[u32], size: Size, changed: bool) -> Result<()> {
        match self {
            Self::Native(window) => window.present(pixels, size, changed),
            #[cfg(target_os = "linux")]
            Self::Layer(layer) => layer.present(pixels, size, changed),
        }
    }
}

#[derive(PartialEq)]
struct Source {
    date: NaiveDate,
    lang: Lang,
    path: Option<PathBuf>,
    modified: [Option<SystemTime>; 2],
}
impl Source {
    fn current() -> Self {
        let root = crate::calendar::data_root("calendar");
        let modified = ["local.sqlite3", "local.sqlite3-wal"]
            .map(|file| root.as_ref()?.join(file).metadata().ok()?.modified().ok());
        Self {
            date: Local::now().date_naive(),
            lang: i18n::current(),
            path: root.map(|r| r.join("local.sqlite3")),
            modified,
        }
    }
}

#[derive(PartialEq)]
struct Snapshot {
    date: NaiveDate,
    lang: Lang,
    enabled: bool,
    month: Option<Month>,
}

#[derive(Default)]
pub(super) struct Wallpaper {
    target: Option<Target>,
    source: Option<Source>,
    next: Option<Instant>,
    reader: Option<JoinHandle<Result<Month>>>,
    frame: Vec<u32>,
    rendered: Option<Size>,
    last: Option<Snapshot>,
    unavailable: bool,
}
impl Wallpaper {
    pub(super) fn event(&mut self, id: WindowId, event: &WindowEvent) {
        if let Some(Target::Native(window)) = &mut self.target {
            window.event(id, event);
        }
    }
    pub(super) fn tick(&mut self, events: &ActiveEventLoop, painter: Option<&mut Painter>) {
        if self.unavailable {
            return;
        }
        if let Err(error) = self.refresh(events, painter) {
            tracing::warn!("Desktop calendar unavailable: {error}");
            *self = Self {
                unavailable: true,
                ..Self::default()
            };
        }
    }
    fn refresh(&mut self, events: &ActiveEventLoop, painter: Option<&mut Painter>) -> Result<()> {
        let mut ready = None;
        let check = self.next.is_none_or(|at| Instant::now() >= at);
        if check {
            self.next = Some(Instant::now() + Duration::from_secs(2));
            let source = Source::current();
            if self.target.is_none() {
                self.target = Some(Target::new(events)?);
            }
            if self.source.as_ref() != Some(&source) {
                if let Some(path) = source.path.clone() {
                    if self.reader.is_none() {
                        let date = source.date;
                        let lang = source.lang;
                        self.reader = Some(
                            std::thread::Builder::new()
                                .name("calendar-view".into())
                                .spawn(move || {
                                    i18n::with_lang(lang, || desktop_month(&path, date))
                                })?,
                        );
                        self.source = Some(source);
                    }
                } else {
                    // Keep the date visible, discard pending private data on live disable.
                    self.reader = None;
                    ready = Some(Ok(Month::default()));
                    self.source = Some(source);
                }
            }
        }
        if self.reader.as_ref().is_some_and(JoinHandle::is_finished) {
            if let Some(reader) = self.reader.take() {
                ready = Some(
                    reader
                        .join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("calendar reader stopped"))),
                );
            }
        }
        let mut changed = false;
        if let (Some(result), Some(source)) = (ready, &self.source) {
            let snapshot = Snapshot {
                date: source.date,
                lang: source.lang,
                enabled: source.path.is_some(),
                month: result.ok(),
            };
            if snapshot.month.is_none() {
                self.source = None; // retry transient locks without a busy loop
                self.next = Some(Instant::now() + Duration::from_secs(10));
            }
            if self.last.as_ref() != Some(&snapshot) {
                self.last = Some(snapshot);
                self.rendered = None;
            }
        }
        if let Some(target) = &mut self.target {
            let Some(size) = target.prepare(events, check)? else {
                return Ok(());
            };
            if let Some(snapshot) = &self.last {
                if self.rendered != Some(size) {
                    let mut temporary;
                    let painter = match painter {
                        Some(p) => p,
                        None => {
                            temporary = Painter::new();
                            &mut temporary
                        }
                    };
                    let count = size.width as usize * size.height as usize;
                    if self.frame.len() != count {
                        self.frame = vec![0; count];
                    }
                    draw::render(painter, snapshot, size, &mut self.frame);
                    self.rendered = Some(size);
                    changed = true;
                }
                target.present(&self.frame, size, changed)?;
            }
        }
        Ok(())
    }
}
