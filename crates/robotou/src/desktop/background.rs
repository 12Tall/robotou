//! One local wallpaper per desktop window, independent of SSH, workspace
//! switches, terminal state and the separate desktop calendar.
mod cache;
mod catalog;
mod panel;
mod render;
#[cfg(test)]
mod tests;

use super::paint;
use cache::Origin;
use catalog::PICTURES;
use image::RgbaImage;
use render::Frame;
use robotou_core::session::{atomic_write, AtomicWrite};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
    time::{Duration, Instant},
};

const INTERVALS: [u64; 6] = [10, 30, 60, 300, 600, 1800];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct Settings {
    enabled: bool,
    index: usize,
    opacity: u8,
    blur: u8,
    playing: bool,
    seconds: u64,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            index: 0,
            opacity: 52,
            blur: 0,
            playing: true,
            seconds: 30,
        }
    }
}
impl Settings {
    fn path() -> Option<PathBuf> {
        robotou_core::config::config_dir().map(|dir| dir.join("workspace-background.toml"))
    }
    fn parse(text: &str) -> Self {
        let mut s: Self = toml::from_str(text).unwrap_or_default();
        s.opacity = s.opacity.min(100);
        s.blur = s.blur.min(12);
        if s.index >= PICTURES.len() {
            s.index = 0
        }
        if !INTERVALS.contains(&s.seconds) {
            s.seconds = 30
        }
        s
    }
    fn save(self) -> bool {
        Self::path()
            .zip(toml::to_string(&self).ok())
            .is_some_and(|(p, data)| {
                atomic_write(&p, data.as_bytes(), AtomicWrite::Replace).is_ok()
            })
    }
}

type Loaded = Option<(RgbaImage, Origin)>;
enum Work {
    Read(usize, Receiver<Loaded>),
    Clear(Receiver<bool>),
}

pub(super) struct Background {
    settings: Settings,
    panel: panel::Panel,
    last: Instant,
    elapsed: Duration,
    save_at: Option<Instant>,
    save_failed: bool,
    clear_pending: bool,
    clear_result: Option<bool>,
    need_load: bool,
    work: Option<Work>,
    image: Option<Arc<RgbaImage>>,
    origin: Origin,
    size: (usize, usize),
    pending: Option<(Frame, Receiver<Vec<u32>>)>,
    frame: Option<(Frame, Vec<u32>)>,
}

impl Background {
    pub(super) fn new() -> Self {
        let settings = Settings::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map_or_else(Settings::default, |text| Settings::parse(&text));
        Self::with_settings(settings)
    }

    fn with_settings(settings: Settings) -> Self {
        Self {
            settings,
            panel: Default::default(),
            last: Instant::now(),
            elapsed: Duration::ZERO,
            save_at: None,
            save_failed: false,
            clear_pending: false,
            clear_result: None,
            need_load: settings.enabled,
            work: None,
            image: None,
            origin: Origin::Preview,
            size: (0, 0),
            pending: None,
            frame: None,
        }
    }

    fn persist(&mut self) {
        if self.save_at.take().is_some() {
            self.save_failed = !self.settings.save();
        }
    }

    fn changed(&mut self) {
        self.save_at = Some(Instant::now() + Duration::from_millis(300));
    }

    fn select(&mut self, index: usize) {
        self.settings.index = index;
        self.elapsed = Duration::ZERO;
        self.last = Instant::now();
        self.clear_result = None;
        self.image = None;
        self.origin = Origin::Preview;
        self.need_load = self.settings.enabled;
        if !self.settings.enabled {
            self.frame = None
        }
    }

    fn advance(&mut self, dt: Duration, visible: bool) -> bool {
        if !visible || !self.settings.enabled || !self.settings.playing || self.panel.confirming() {
            return false;
        }
        self.elapsed += dt;
        if self.elapsed < Duration::from_secs(self.settings.seconds) {
            return false;
        }
        self.select((self.settings.index + 1) % PICTURES.len());
        true
    }

    fn poll_io(&mut self, visible: bool) -> bool {
        let mut dirty = false;
        if let Some(work) = self.work.take() {
            match &work {
                Work::Read(index, rx) => match rx.try_recv() {
                    Err(TryRecvError::Empty) => self.work = Some(work),
                    result => {
                        if self.settings.enabled
                            && *index == self.settings.index
                            && !self.clear_pending
                        {
                            if let Ok(Some((image, origin))) = result {
                                self.image = Some(Arc::new(image));
                                self.origin = origin;
                            }
                            self.need_load = false;
                        }
                        dirty = true;
                    }
                },
                Work::Clear(rx) => match rx.try_recv() {
                    Err(TryRecvError::Empty) => self.work = Some(work),
                    result => {
                        self.clear_result = Some(result.unwrap_or(false));
                        dirty = true
                    }
                },
            }
        }
        // Serialize cache mutations. A late download cannot recreate an
        // entry after Clear, and repeated clicks cannot spawn a request storm.
        if self.work.is_none() {
            if std::mem::take(&mut self.clear_pending) {
                let (tx, rx) = mpsc::channel();
                self.work = Some(Work::Clear(rx));
                let _ = std::thread::Builder::new()
                    .name("background-clear".into())
                    .spawn(move || {
                        let _ =
                            tx.send(cache::root().is_some_and(|dir| cache::clear(&dir).is_ok()));
                    });
            } else if visible && std::mem::take(&mut self.need_load) && self.settings.enabled {
                let index = self.settings.index;
                let (tx, rx) = mpsc::channel();
                self.work = Some(Work::Read(index, rx));
                let _ = std::thread::Builder::new()
                    .name("background-image".into())
                    .spawn(move || {
                        let _ = tx.send(cache::original(&PICTURES[index]));
                    });
            }
        }
        dirty
    }

    fn frame_key(&self) -> Option<Frame> {
        let (width, height) = self.size;
        let s = self.settings;
        if !s.enabled
            || s.opacity == 0
            || width == 0
            || height == 0
            || width.saturating_mul(height) > 16_777_216
        {
            return None;
        }
        Some(Frame {
            width,
            height,
            index: s.index,
            opacity: s.opacity,
            blur: s.blur,
            original: self.image.is_some(),
        })
    }

    fn poll_frame(&mut self, visible: bool) -> bool {
        let mut dirty = false;
        let wanted = self.frame_key();
        if let Some((key, rx)) = self.pending.take() {
            match rx.try_recv() {
                Ok(pixels) if wanted == Some(key) => {
                    self.frame = Some((key, pixels));
                    dirty = true;
                }
                Err(TryRecvError::Empty) => self.pending = Some((key, rx)),
                _ => (),
            }
        }
        let Some(key) = wanted else {
            self.frame = None;
            return dirty;
        };
        if visible
            && self.pending.is_none()
            && !self.frame.as_ref().is_some_and(|(ready, _)| *ready == key)
        {
            let image = self.image.clone();
            let (tx, rx) = mpsc::channel();
            self.pending = Some((key, rx));
            let _ = std::thread::Builder::new()
                .name("background-render".into())
                .spawn(move || {
                    let pic = &PICTURES[key.index];
                    let source = image.unwrap_or_else(|| Arc::new(render::preview(pic)));
                    let _ = tx.send(render::compose(key, pic, &source));
                });
        }
        dirty
    }

    pub(super) fn tick(&mut self, visible: bool, focused: bool) -> bool {
        let now = Instant::now();
        let delta = now.saturating_duration_since(self.last);
        self.last = now;
        let mut dirty = self.advance(delta, visible && focused);
        if self.save_at.is_some_and(|t| t <= now) {
            self.persist();
            dirty = true;
        }
        dirty |= self.poll_io(visible);
        dirty |= self.poll_frame(visible);
        dirty
    }

    pub(super) fn pixels(&mut self, width: usize, height: usize) -> Option<&[u32]> {
        self.size = (width, height);
        let (frame, data) = self.frame.as_ref()?;
        (self.settings.enabled
            && self.settings.opacity != 0
            && frame.width == width
            && frame.height == height)
            .then_some(data.as_slice())
    }
}
impl Drop for Background {
    fn drop(&mut self) {
        self.persist()
    }
}
