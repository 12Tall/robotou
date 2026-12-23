//! One read-only desktop surface per process, independent of workspace visibility.
mod draw;
mod native;
mod popup;
#[cfg(target_os = "linux")]
mod wayland;
mod weather;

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

const WIDTH: u32 = 434;
const HEIGHT: u32 = 476;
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
    plain_double_click: bool,
    month: Option<Month>,
    clocks: Vec<String>,
    weather: String,
}

#[cfg(target_os = "linux")]
fn grid_input(size: Size) -> ratatui::layout::Rect {
    let px = |v: u32| (v * size.width / WIDTH) as u16;
    ratatui::layout::Rect::new(px(18), px(70), px(WIDTH - 36), px(252))
}
fn settings_input(size: Size) -> ratatui::layout::Rect {
    let px = |v: u32| (v * size.width / WIDTH) as u16;
    ratatui::layout::Rect::new(px(157), px(4), px(120), px(33))
}
struct Click {
    size: Size,
    x: f64,
    y: f64,
    ctrl: bool,
    at: Instant,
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
    config_stamp: Option<SystemTime>,
    zones: Vec<chrono_tz::Tz>,
    weather: weather::Weather,
    pub(super) request_settings: bool,
    last_click: Option<(Instant, NaiveDate)>,
    plain_double_click: bool,
    request_calendar: bool,
    popup: Option<popup::Popup>,
}
fn zones(value: &str) -> Vec<chrono_tz::Tz> {
    let mut zones = Vec::new();
    for tz in value.split(',').filter_map(|s| s.trim().parse().ok()) {
        if !zones.contains(&tz) {
            zones.push(tz);
        }
        if zones.len() == 2 {
            break;
        }
    }
    zones
}

fn clocks(zones: &[chrono_tz::Tz]) -> Vec<String> {
    let here = Local::now();
    let mut labels = vec![format!("{} {}", i18n::tr("Local"), here.format("%H:%M"))];
    for &zone in zones {
        let there = here.with_timezone(&zone);
        let shift = (there.date_naive() - here.date_naive()).num_days();
        let suffix = if shift == 0 {
            String::new()
        } else {
            format!("{shift:+}")
        };
        let city = zone
            .name()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .replace('_', " ");
        let label = robotou_core::cells::cut(&city, if suffix.is_empty() { 8 } else { 6 });
        labels.push(format!("{label} {}{suffix}", there.format("%H:%M")));
    }
    labels
}

impl Wallpaper {
    fn click(&mut self, events: &ActiveEventLoop, click: Click) {
        let previous = self.last_click.take();
        if settings_input(click.size).contains((click.x as u16, click.y as u16).into()) {
            self.request_settings = true;
            return;
        }
        let Some(snapshot) = &self.last else { return };
        let Some(day) = draw::date_at(snapshot.date, click.size, click.x, click.y) else {
            return;
        };
        if (click.ctrl || snapshot.plain_double_click)
            && previous.is_some_and(|(at, old)| {
                old == day && click.at.saturating_duration_since(at) < Duration::from_millis(500)
            })
        {
            if let Some(popup) = &self.popup {
                if popup.busy() || popup.date == day {
                    popup.focus();
                    return;
                }
            }
            if let Some(root) = crate::calendar::data_root("calendar") {
                match popup::Popup::new(events, day, root) {
                    Ok(popup) => {
                        popup.focus();
                        self.popup = Some(popup);
                        return;
                    }
                    Err(error) => tracing::warn!("Calendar day window unavailable: {error}"),
                }
            }
            // The wallpaper is visible even on a fresh profile. Show the
            // normal enablement prompt instead of ignoring the gesture.
            self.request_calendar = true;
        } else {
            // With on-demand focus Wayland can deliver the first press
            // before the keyboard enters. Require Ctrl on the second press.
            self.last_click = Some((click.at, day));
        }
    }

    pub(super) fn take_calendar_request(&mut self) -> bool {
        std::mem::take(&mut self.request_calendar)
    }

    pub(super) fn event(&mut self, events: &ActiveEventLoop, id: WindowId, event: &WindowEvent) {
        if let Some(popup) = &mut self.popup {
            if popup.event(id, event) {
                self.popup = None;
                self.next = None;
            }
        }
        if let Some(Target::Native(window)) = &mut self.target {
            if let Some(click) = window.event(id, event) {
                self.click(events, click);
            }
        }
    }
    pub(super) fn tick(&mut self, events: &ActiveEventLoop, painter: Option<&mut Painter>) {
        if self.unavailable {
            return;
        }
        if let Some(popup) = &mut self.popup {
            popup.tick();
        }
        #[cfg(target_os = "linux")]
        if let Some(Target::Layer(layer)) = &mut self.target {
            for click in layer.clicks() {
                self.click(events, click);
            }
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
            let stamp = robotou_core::config::config_path()
                .and_then(|p| p.metadata().ok()?.modified().ok());
            if stamp != self.config_stamp {
                self.config_stamp = stamp;
                let cfg = crate::persist::user_config_text()
                    .parse::<toml::Table>()
                    .unwrap_or_default();
                let desktop = cfg.get("desktop");
                self.weather.configure(
                    desktop
                        .and_then(|d| d.get("weather_city")?.as_str())
                        .unwrap_or_default(),
                );
                self.zones = desktop
                    .and_then(|d| d.get("world_clocks")?.as_str())
                    .map(zones)
                    .unwrap_or_default();
                self.plain_double_click = desktop
                    .and_then(|d| d.get("calendar_plain_double_click")?.as_bool())
                    .unwrap_or(false);
            }
            let weather = self.weather.poll();
            if let Some(last) = &mut self.last {
                if last.weather != weather {
                    last.weather = weather.to_string();
                    self.rendered = None;
                }
                let time = clocks(&self.zones);
                if last.clocks != time || last.plain_double_click != self.plain_double_click {
                    last.plain_double_click = self.plain_double_click;
                    last.clocks = time;
                    self.rendered = None;
                }
            }
            if source.path.is_none() {
                self.popup = None;
            }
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
                plain_double_click: self.plain_double_click,
                month: result.ok(),
                clocks: clocks(&self.zones),
                weather: self.weather.poll().to_string(),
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
