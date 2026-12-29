//! One local wallpaper per desktop window, independent of SSH, workspace
//! switches, terminal state and the separate desktop calendar.
mod cache;
mod catalog;
mod discovery;
mod likes;
mod panel;
mod render;
#[cfg(test)]
mod tests;

use super::paint;
use cache::Origin;
use catalog::{GROUP, PICTURES};
use discovery::Gallery;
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
/// After a failed download only the disk cache is consulted until F5 or expiry.
const RETRY: Duration = Duration::from_secs(120);

/// Step within the group of `index`, never into another source.
fn collection(index: usize, total: usize) -> std::ops::Range<usize> {
    if index < GROUP {
        0..GROUP
    } else {
        GROUP..total
    }
}
fn cycle(index: usize, delta: i32, total: usize) -> usize {
    let range = collection(index, total);
    range.start + ((index - range.start) as i32 + delta).rem_euclid(range.len() as i32) as usize
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct Settings {
    enabled: bool,
    /// Runtime index. Persist all selections by digest across catalog updates.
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
        if s.index >= PICTURES.len() + discovery::LIMIT {
            s.index = 0
        }
        if !INTERVALS.contains(&s.seconds) {
            s.seconds = 30
        }
        s
    }
    fn restore(text: &str, gallery: &Gallery) -> Self {
        let mut s = Self::parse(text);
        let saved = toml::from_str::<toml::Table>(text).ok();
        s.index = if let Some(id) = saved.as_ref().and_then(|t| t.get("picture")?.as_str()) {
            gallery
                .index_of(id)
                .unwrap_or(if s.index >= GROUP { GROUP } else { 0 })
        } else {
            // linux.16/17 used five fixed slots for each source. A removed
            // picture falls back to the first landscape from the same source.
            match s.index {
                0..=2 => s.index,
                8 => GROUP + 1,
                5.. => GROUP,
                _ => 0,
            }
        };
        s
    }

    fn save(self, gallery: &Gallery) -> bool {
        let Ok(mut text) = toml::to_string(&self) else {
            return false;
        };
        text.push_str(&format!(
            "picture = {:?}\n",
            gallery.picture(self.index).sha256
        ));
        Self::path()
            .is_some_and(|p| atomic_write(&p, text.as_bytes(), AtomicWrite::Replace).is_ok())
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
    gallery: Gallery,
    refreshing: Option<Receiver<Option<Gallery>>>,
    next_refresh: u64,
    likes: likes::Likes,
    last: Instant,
    elapsed: Duration,
    save_at: Option<Instant>,
    save_failed: bool,
    clear_pending: bool,
    clear_result: Option<bool>,
    need_load: bool,
    need_fetch: bool,
    retry_at: Option<Instant>,
    reading: Option<(usize, Receiver<Loaded>)>,
    work: Option<Work>,
    image: Option<Arc<RgbaImage>>,
    origin: Origin,
    size: (usize, usize),
    pending: Option<(Frame, Receiver<Vec<u32>>)>,
    frame: Option<(Frame, Vec<u32>)>,
}

impl Background {
    pub(super) fn new() -> Self {
        let text = Settings::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        let gallery = Gallery::load();
        let settings = Settings::restore(&text, &gallery);
        let mut bg = Self::with_settings(settings);
        bg.next_refresh = gallery.due();
        bg.gallery = gallery;
        bg.likes = likes::Likes::load();
        bg.select(settings.index);
        bg
    }

    fn with_settings(settings: Settings) -> Self {
        Self {
            settings,
            panel: Default::default(),
            gallery: Gallery::default(),
            refreshing: None,
            next_refresh: 0,
            likes: Default::default(),
            last: Instant::now(),
            elapsed: Duration::ZERO,
            save_at: None,
            save_failed: false,
            clear_pending: false,
            clear_result: None,
            need_load: settings.enabled,
            need_fetch: false,
            retry_at: None,
            reading: None,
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
            self.save_failed = !(self.settings.save(&self.gallery) & self.likes.save());
        }
    }

    fn changed(&mut self) {
        self.save_at = Some(Instant::now() + Duration::from_millis(300));
    }

    pub(super) fn heart(&self) -> Option<super::titlebar::Heart> {
        if !self.settings.enabled || self.settings.opacity == 0 {
            return None;
        }
        // The previous slide remains visible while a new one is composited.
        let index = self.frame.as_ref()?.0.index;
        Some(super::titlebar::Heart {
            index,
            count: self.likes.count(self.gallery.picture(index).sha256),
            highlight: self.likes.asking(),
        })
    }

    pub(super) fn like_visible(&mut self, index: usize) {
        if self.heart().is_some_and(|h| h.index == index) && !self.panel.confirming() {
            self.like(index);
        }
    }

    pub(super) fn exclude_visible(&mut self, index: usize) {
        if self.heart().is_some_and(|h| h.index == index) && !self.panel.confirming() {
            self.exclude(index);
        }
    }

    fn excluded(&self, index: usize) -> bool {
        self.likes.hidden(self.gallery.picture(index).sha256)
    }

    fn available(&self) -> Vec<usize> {
        collection(self.settings.index, self.gallery.len())
            .filter(|&i| !self.excluded(i))
            .collect()
    }

    fn next_allowed(&self, index: usize, step: i32) -> Option<usize> {
        let mut i = index;
        for _ in collection(index, self.gallery.len()) {
            if !self.excluded(i) {
                return Some(i);
            }
            i = cycle(i, step, self.gallery.len());
        }
        None
    }

    fn exclude(&mut self, index: usize) {
        if self.excluded(index) {
            return;
        }
        self.likes.hide(self.gallery.picture(index).sha256);
        self.frame = None;
        self.select(self.settings.index);
        self.changed();
    }

    fn last_excluded(&self) -> Option<usize> {
        let range = collection(self.settings.index, self.gallery.len());
        self.likes
            .last_hidden()
            .find_map(|id| self.gallery.index_of(id).filter(|i| range.contains(i)))
    }

    fn restore_last(&mut self) {
        if let Some(i) = self.last_excluded() {
            self.likes.restore(self.gallery.picture(i).sha256);
            self.select(i);
            self.changed();
        }
    }

    fn like(&mut self, index: usize) {
        if self.excluded(index) {
            return;
        }
        self.likes.add(self.gallery.picture(index).sha256);
        self.elapsed = Duration::ZERO;
        self.changed();
    }

    fn select(&mut self, index: usize) {
        if self.likes.asking() {
            self.likes.later();
        }
        if (index < GROUP) != (self.settings.index < GROUP) {
            self.likes.reset_order();
            self.retry_at = None;
        }
        let allowed = self.next_allowed(index, 1);
        self.settings.index = allowed.unwrap_or(index);
        self.elapsed = Duration::ZERO;
        self.last = Instant::now();
        self.clear_result = None;
        self.image = None;
        self.origin = Origin::Preview;
        self.need_load = self.settings.enabled && allowed.is_some();
        self.need_fetch = false;
        if !self.need_load {
            self.frame = None
        }
    }

    fn wants(&self, index: usize) -> bool {
        self.settings.enabled && index == self.settings.index && !self.excluded(index)
    }

    fn offline(&self) -> bool {
        self.retry_at.is_some_and(|t| t > Instant::now())
    }

    fn loading(&self) -> bool {
        let i = self.settings.index;
        self.need_load
            || (self.need_fetch && !self.offline())
            || self.reading.as_ref().is_some_and(|(r, _)| *r == i)
            || matches!(self.work, Some(Work::Read(w, _)) if w == i)
    }

    fn advance(&mut self, dt: Duration, visible: bool) -> bool {
        if !visible || !self.settings.enabled || !self.settings.playing || self.panel.confirming() {
            return false;
        }
        self.elapsed += dt;
        if self.elapsed < Duration::from_secs(self.settings.seconds) {
            return false;
        }
        let available = self.available();
        if available.len() < 2 {
            self.elapsed = Duration::ZERO;
            return false;
        }
        let counts = available
            .iter()
            .map(|&i| self.likes.count(self.gallery.picture(i).sha256))
            .collect::<Vec<_>>();
        let current = available
            .iter()
            .position(|&i| i == self.settings.index)
            .unwrap_or(0);
        let next = self.likes.next(current, &counts);
        self.select(available[next]);
        true
    }

    fn poll_io(&mut self, visible: bool) -> bool {
        let mut dirty = false;
        // Disk reads run beside a slow download, so a cached picture shows
        // at once. Results for another picture are dropped.
        if let Some((index, rx)) = self.reading.take() {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => self.reading = Some((index, rx)),
                result => {
                    if self.wants(index) && !self.clear_pending {
                        match result {
                            Ok(Some((image, origin))) => {
                                self.image = Some(Arc::new(image));
                                self.origin = origin;
                            }
                            _ => self.need_fetch = self.image.is_none(),
                        }
                    }
                    dirty = true;
                }
            }
        }
        if let Some(work) = self.work.take() {
            match &work {
                Work::Read(index, rx) => match rx.try_recv() {
                    Err(TryRecvError::Empty) => self.work = Some(work),
                    result => {
                        let loaded = result.ok().flatten();
                        if loaded.is_none() && (*index < GROUP) == (self.settings.index < GROUP) {
                            self.retry_at = Some(Instant::now() + RETRY);
                        }
                        if self.wants(*index) && !self.clear_pending {
                            self.need_fetch = loaded.is_none() && self.image.is_none();
                            if let Some((image, origin)) = loaded {
                                self.retry_at = None;
                                self.image = Some(Arc::new(image));
                                self.origin = origin;
                            }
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
                let gallery = self.gallery.clone();
                let _ = std::thread::Builder::new()
                    .name("background-clear".into())
                    .spawn(move || {
                        let _ = tx.send(
                            cache::root().is_some_and(|dir| cache::clear(&dir, &gallery).is_ok()),
                        );
                    });
            } else if visible
                && self.settings.enabled
                && self.reading.is_none()
                && !self.need_load
                && !self.offline()
                && std::mem::take(&mut self.need_fetch)
            {
                let index = self.settings.index;
                let (tx, rx) = mpsc::channel();
                self.work = Some(Work::Read(index, rx));
                let gallery = self.gallery.clone();
                let _ = std::thread::Builder::new()
                    .name("background-image".into())
                    .spawn(move || {
                        let _ = tx.send(cache::original(&gallery.picture(index)));
                    });
            }
        }
        let clearing = self.clear_pending || matches!(self.work, Some(Work::Clear(_)));
        if visible
            && !clearing
            && self.settings.enabled
            && self.reading.is_none()
            && std::mem::take(&mut self.need_load)
        {
            let index = self.settings.index;
            let (tx, rx) = mpsc::channel();
            self.reading = Some((index, rx));
            let gallery = self.gallery.clone();
            let _ = std::thread::Builder::new()
                .name("background-cache".into())
                .spawn(move || {
                    let _ = tx.send(cache::cached(&gallery.picture(index)));
                });
        }
        dirty
    }

    fn frame_key(&self) -> Option<Frame> {
        let (width, height) = self.size;
        let s = self.settings;
        if !self.wants(s.index)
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
            let gallery = self.gallery.clone();
            let _ = std::thread::Builder::new()
                .name("background-render".into())
                .spawn(move || {
                    let pic = &gallery.picture(key.index);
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
        dirty |= self.poll_discovery(visible);
        dirty |= self.poll_io(visible);
        dirty |= self.poll_frame(visible);
        let can_ask = visible
            && focused
            && !self.panel.open
            && self.settings.enabled
            && self.settings.opacity > 0
            && self
                .frame
                .as_ref()
                .is_some_and(|(key, _)| key.index == self.settings.index);
        dirty |= self.likes.tick(delta, can_ask);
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
