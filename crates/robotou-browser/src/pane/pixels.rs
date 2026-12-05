//! The pixel view: the page as Chromium draws it, streamed into the pane as an image (Kitty,
//! iTerm2 or sixel graphics where the terminal has them; block octants in VTE terminals without
//! them; coloured half blocks elsewhere), with clicks, the wheel and typing sent to the page.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::DynamicImage;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Rect, Size};
use ratatui::style::{Color, Style};
use ratatui::widgets::Widget;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::halfblocks::Halfblocks;
use ratatui_image::protocol::kitty::Kitty;
use ratatui_image::protocol::Protocol;
use ratatui_image::{Image, Resize};
use robotou_core::t;

use super::octants::Octants;
use crate::chromium::{Frame, Page};
use crate::term_probe::{probed, Probed};

/// The narrowest page width, in pixels: narrower and sites switch to their phone layout.
const MIN_WIDTH: u32 = 1024;

/// The zoom steps, as in a desktop browser.
const ZOOMS: [f64; 10] = [0.5, 0.67, 0.8, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0, 4.0];

/// How images are shown, from `[browser] graphics`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Graphics {
    /// Worked out from the environment: see [`detect`].
    #[default]
    Auto,
    Kitty,
    Sixel,
    Iterm2,
    /// Block octants, 2×4 dots a cell: see [`super::octants`].
    Octants,
    Halfblocks,
}

impl Graphics {
    /// Reads `auto`, `kitty`, `sixel`, `iterm2` or `halfblocks`.
    pub fn parse(text: &str) -> Option<Graphics> {
        Some(match text {
            "auto" => Graphics::Auto,
            "kitty" => Graphics::Kitty,
            "sixel" => Graphics::Sixel,
            "iterm2" => Graphics::Iterm2,
            "octants" => Graphics::Octants,
            "halfblocks" => Graphics::Halfblocks,
            _ => return None,
        })
    }
}

/// The image protocol the terminal has, from what it says about itself in the environment
/// (`env` reads a variable). Inside tmux, and for terminals not known here, `None`: then what
/// the terminal answered at start decides (see [`crate::term_probe`]).
pub fn detect(env: impl Fn(&str) -> Option<String>) -> Option<ProtocolType> {
    let has = |name: &str| env(name).is_some_and(|v| !v.is_empty());
    let term = env("TERM").unwrap_or_default();
    let program = env("TERM_PROGRAM").unwrap_or_default();
    // tmux passes images through only when set up for it: half blocks always work.
    if has("TMUX") || term.starts_with("tmux") || term.starts_with("screen") {
        return None;
    }
    if has("KITTY_WINDOW_ID")
        || term == "xterm-kitty"
        || term == "xterm-ghostty"
        || program == "ghostty"
        || program == "WezTerm"
    {
        return Some(ProtocolType::Kitty);
    }
    // LC_TERMINAL is iTerm2's own, and crosses SSH with the locale settings.
    if program == "iTerm.app"
        || has("ITERM_SESSION_ID")
        || env("LC_TERMINAL").as_deref() == Some("iTerm2")
    {
        return Some(ProtocolType::Iterm2);
    }
    if has("WT_SESSION")
        || term.starts_with("foot")
        || term.starts_with("mlterm")
        || term.starts_with("contour")
        || has("KONSOLE_VERSION")
    {
        return Some(ProtocolType::Sixel);
    }
    None
}

/// The size of a character cell in pixels: as the terminal answered at start, else from the
/// window size it reports; else, with `guess` (Windows Terminal, which reports none, or a method
/// named in the settings), a small guess: an image a little small beats one that spills over
/// its neighbours.
fn cell_pixels(probed: Probed, guess: bool) -> Option<(u16, u16)> {
    if probed.cell.is_some() {
        return probed.cell;
    }
    if let Ok(size) = ratatui::crossterm::terminal::window_size() {
        if size.width > 0 && size.height > 0 && size.columns > 0 && size.rows > 0 {
            return Some((size.width / size.columns, size.height / size.rows));
        }
    }
    guess.then_some((8, 16))
}

/// Whether the terminal is VTE 0.80 or later (GNOME Terminal, Tilix, Terminator…), which draws
/// block octants itself, whatever the font.
fn vte_draws_octants(env: impl Fn(&str) -> Option<String>) -> bool {
    env("VTE_VERSION")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .is_some_and(|v| v >= 8000)
}

/// How a view draws frames: with an image protocol (or half blocks) through `Picker`, or as
/// octants with cells of this many pixels.
#[derive(Clone)]
enum Method {
    Picker(Picker),
    Octants((u16, u16)),
}

impl Method {
    fn name(&self) -> &'static str {
        match self {
            Method::Picker(picker) => protocol_name(picker.protocol_type()),
            Method::Octants(_) => "octants",
        }
    }

    /// A character cell in pixels.
    fn cell(&self) -> (u16, u16) {
        match self {
            Method::Picker(picker) => {
                let font = picker.font_size();
                (font.width.max(1), font.height.max(1))
            }
            Method::Octants(cell) => *cell,
        }
    }

    fn pace(&self) -> Duration {
        match self {
            Method::Picker(picker) => pace(picker.protocol_type()),
            Method::Octants(_) => Duration::from_millis(100),
        }
    }
}

/// How to show images here: `choice` from the settings, or worked out from the environment:
/// an image protocol, else octants in a VTE that draws them, else half blocks.
fn method(choice: Graphics) -> Method {
    let env = |name: &str| std::env::var(name).ok();
    let octants = match choice {
        Graphics::Octants => true,
        Graphics::Auto => {
            let probed = probed();
            // A VTE draws octants: the one robotou runs in, or (inside tmux) the one around it.
            let vte = vte_draws_octants(env) || probed.outer_vte.is_some_and(|v| v >= 8000);
            detect(env).is_none() && !probed.kitty && !probed.sixel && !probed.outer_sixel && vte
        }
        _ => false,
    };
    if octants {
        return Method::Octants(cell_pixels(probed(), true).unwrap_or((10, 20)));
    }
    Method::Picker(picker(choice))
}

/// How to show images here with an image protocol: `choice` from the settings, or worked out
/// from the environment. Falls back to half blocks when the cell size in pixels is not known.
fn picker(choice: Graphics) -> Picker {
    let probed = probed();
    let protocol = match choice {
        // Inside tmux, sixel the terminal around it has goes to it through tmux (the picker
        // wraps it for tmux's passthrough).
        Graphics::Auto => detect(|name| std::env::var(name).ok()).or(if probed.kitty {
            Some(ProtocolType::Kitty)
        } else if probed.sixel || probed.outer_sixel {
            Some(ProtocolType::Sixel)
        } else {
            None
        }),
        Graphics::Kitty => Some(ProtocolType::Kitty),
        Graphics::Sixel => Some(ProtocolType::Sixel),
        Graphics::Iterm2 => Some(ProtocolType::Iterm2),
        Graphics::Halfblocks | Graphics::Octants => None,
    };
    let interactive = std::io::stdout().is_terminal();
    // A method named in the settings is used even when the cell size is not known: then with
    // a guess, as for Windows Terminal.
    let named = choice != Graphics::Auto;
    let cell = cell_pixels(probed, named || std::env::var_os("WT_SESSION").is_some());
    match (protocol, cell, interactive) {
        (Some(protocol), Some(cell), true) => {
            // The only way to set the protocol without asking the terminal (see `detect`).
            #[allow(deprecated)]
            let mut picker = Picker::from_fontsize(cell.into());
            picker.set_protocol_type(protocol);
            picker
        }
        _ => Picker::halfblocks(),
    }
}

/// The name of how images are shown, for the status line.
fn protocol_name(protocol: ProtocolType) -> &'static str {
    match protocol {
        ProtocolType::Halfblocks => "half blocks",
        ProtocolType::Sixel => "sixel",
        ProtocolType::Kitty => "kitty graphics",
        ProtocolType::Iterm2 => "iTerm2 images",
    }
}

/// The pixel view of a pane: the Chromium tab, and the image last made from its frames.
pub(super) struct PixelView {
    page: Arc<Page>,
    method: Method,
    /// The pane area the frames are streamed for, and the page size in CSS pixels for it.
    area: Rect,
    viewport: (u32, u32),
    /// Index in [`ZOOMS`].
    zoom: usize,
    /// Counts area changes, so an image made for an earlier size is not shown.
    generation: u64,
    /// The image on screen.
    image: Option<Made>,
    encoder: Encoder,
}

/// A frame made ready to draw.
enum Made {
    Image(Protocol),
    Cells(Octants),
}

impl PixelView {
    pub(super) fn new(page: Arc<Page>, graphics: Graphics) -> PixelView {
        let method = method(graphics);
        PixelView {
            encoder: Encoder::start(method.clone()),
            page,
            method,
            area: Rect::default(),
            viewport: (0, 0),
            zoom: ZOOMS.iter().position(|z| *z == 1.0).unwrap_or(0),
            generation: 0,
            image: None,
        }
    }

    pub(super) fn page(&self) -> &Arc<Page> {
        &self.page
    }

    /// How images are shown here, and the zoom when it is not 100%, for the status line.
    pub(super) fn method(&self) -> String {
        match self.zoom_percent() {
            100 => self.method.name().to_string(),
            percent => format!("{} · {percent}%", self.method.name()),
        }
    }

    /// How to get a sharper view, when there is a way: a VTE drawing octants shows real images
    /// once sixel is on in its profile (off by default).
    pub(super) fn sharper(&self) -> Option<&'static str> {
        let vte = probed().outer_vte.is_some()
            || std::env::var_os("VTE_VERSION").is_some_and(|v| !v.is_empty());
        (matches!(self.method, Method::Octants(_)) && vte).then_some(
            "for full resolution, turn on SIXEL images in GNOME Terminal (Preferences → your \
             profile → Compatibility), then restart robotou",
        )
    }

    fn zoom_percent(&self) -> u32 {
        (ZOOMS[self.zoom] * 100.0).round() as u32
    }

    /// Zooms in (`step` > 0), out (< 0) or back to 100% (0); the page is laid out again at the
    /// next draw. Returns what to tell the user.
    pub(super) fn zoom(&mut self, step: i32) -> String {
        let normal = ZOOMS.iter().position(|z| *z == 1.0).unwrap_or(0);
        self.zoom = match step {
            0 => normal,
            _ => (self.zoom as i64 + i64::from(step.signum())).clamp(0, ZOOMS.len() as i64 - 1)
                as usize,
        };
        // Streams again for the same area at the new zoom.
        self.area = Rect::default();
        t!(
            "zoom {percent}% (Alt+= in, Alt+- out, Alt+0 100%)",
            percent = self.zoom_percent()
        )
    }

    /// Whether a frame has been drawn yet.
    #[cfg(test)]
    pub(super) fn shown_any(&self) -> bool {
        self.image.is_some()
    }

    /// Hands a new frame to the encoder; true when an image is ready to be drawn.
    pub(super) fn pump(&mut self) -> bool {
        if self.area.width > 0 && self.area.height > 0 {
            if let Some(frame) = self.page.frame() {
                self.encoder.submit(Job {
                    frame,
                    size: Size::new(self.area.width, self.area.height),
                    generation: self.generation,
                });
            }
        }
        self.encoder.ready()
    }

    /// Draws the page into `area`: the newest image made from its frames, scaled to fit.
    /// Streams frames sized for `area` from the first draw on, and again when it changes size.
    /// Never waits: frames are made into images on the encoder's thread.
    pub(super) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        if area != self.area {
            let (cell_w, cell_h) = self.method.cell();
            let width = u32::from(area.width) * u32::from(cell_w);
            let height = u32::from(area.height) * u32::from(cell_h);
            // Keep the pane's shape, at least desktop-wide at 100%.
            let scale = (f64::from(MIN_WIDTH) / f64::from(width)).max(1.0);
            let device = (
                (f64::from(width) * scale).round() as u32,
                (f64::from(height) * scale).round() as u32,
            );
            let zoom = ZOOMS[self.zoom];
            self.viewport = (
                ((f64::from(device.0) / zoom).round() as u32).max(1),
                ((f64::from(device.1) / zoom).round() as u32).max(1),
            );
            self.page.start_frames(device.0, device.1, zoom);
            self.area = area;
            self.generation += 1;
            self.image = None;
        }
        self.pump();
        if let Some(made) = self.encoder.take(self.generation) {
            self.image = Some(made);
        }
        match &self.image {
            Some(Made::Image(image)) => Image::new(image).render(area, buf),
            Some(Made::Cells(cells)) => cells.render(area, buf),
            None => {
                let style = Style::default().fg(Color::DarkGray);
                buf.set_string(
                    area.x + 1,
                    area.y,
                    t!("loading the page in Chromium…"),
                    style,
                );
            }
        }
    }

    /// The page pixel under the cell (`column`, `row`) of the page area, when it is on it.
    fn pixel(&self, column: u16, row: u16) -> Option<(f64, f64)> {
        let area = self.area;
        if column >= area.width || row >= area.height {
            return None;
        }
        let x = (f64::from(column) + 0.5) * f64::from(self.viewport.0) / f64::from(area.width);
        let y = (f64::from(row) + 0.5) * f64::from(self.viewport.1) / f64::from(area.height);
        Some((x, y))
    }

    /// Sends a click or the wheel at (`column`, `row`) of the page area to the page. False
    /// when it was not over the page.
    pub(super) fn mouse(&self, ev: MouseEvent, column: u16, row: u16) -> bool {
        let Some((x, y)) = self.pixel(column, row) else {
            return false;
        };
        match ev.kind {
            MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left) => {
                self.page.click(x, y)
            }
            MouseEventKind::ScrollDown => self.page.wheel(x, y, 120.0),
            MouseEventKind::ScrollUp => self.page.wheel(x, y, -120.0),
            _ => return false,
        }
        true
    }

    /// Sends a key to the page: text is typed, the named keys pressed. False for keys the page
    /// does not take (the pane's own, with Ctrl or Alt).
    pub(super) fn key(&self, key: KeyEvent) -> bool {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let name = match key.code {
            KeyCode::Char(c) => {
                self.page.type_text(&c.to_string());
                return true;
            }
            KeyCode::Enter => "Enter",
            KeyCode::Backspace => "Backspace",
            KeyCode::Tab | KeyCode::BackTab => "Tab",
            KeyCode::Esc => "Escape",
            KeyCode::Delete => "Delete",
            KeyCode::Up => "ArrowUp",
            KeyCode::Down => "ArrowDown",
            KeyCode::Left => "ArrowLeft",
            KeyCode::Right => "ArrowRight",
            KeyCode::PageUp => "PageUp",
            KeyCode::PageDown => "PageDown",
            KeyCode::Home => "Home",
            KeyCode::End => "End",
            _ => return false,
        };
        self.page.press(name, shift || key.code == KeyCode::BackTab)
    }
}

/// A frame to make into an image of `size` cells.
struct Job {
    frame: Frame,
    size: Size,
    generation: u64,
}

/// Makes frames into images on a thread of its own, newest frame first: a frame that comes
/// while one is being made replaces any other waiting. Paced so the terminal can take in an
/// image before the next comes. Ends with the view.
struct Encoder {
    jobs: Sender<Job>,
    done: Arc<Mutex<Option<(u64, Made)>>>,
}

impl Encoder {
    fn start(method: Method) -> Encoder {
        let (jobs, inbox) = mpsc::channel();
        let done = Arc::new(Mutex::new(None));
        let out = Arc::clone(&done);
        let _ = thread::Builder::new()
            .name("robotou-pixels".into())
            .spawn(move || encode_loop(&method, &inbox, &out));
        Encoder { jobs, done }
    }

    fn submit(&self, job: Job) {
        let _ = self.jobs.send(job);
    }

    fn ready(&self) -> bool {
        self.done.lock().is_ok_and(|done| done.is_some())
    }

    /// The image made, when it was made for `generation`.
    fn take(&self, generation: u64) -> Option<Made> {
        let (made_for, image) = self.done.lock().ok()?.take()?;
        (made_for == generation).then_some(image)
    }
}

fn encode_loop(method: &Method, inbox: &Receiver<Job>, done: &Mutex<Option<(u64, Made)>>) {
    let kitty_id = next_kitty_id();
    while let Ok(mut job) = inbox.recv() {
        while let Ok(newer) = inbox.try_recv() {
            job = newer;
        }
        let started = Instant::now();
        let made = match method {
            Method::Picker(picker) => encode(picker, kitty_id, &job).map(Made::Image),
            Method::Octants(cell) => image::load_from_memory(&job.frame.data)
                .ok()
                .map(|image| Made::Cells(Octants::new(&image, job.size, *cell))),
        };
        let Some(image) = made else {
            continue;
        };
        if let Ok(mut slot) = done.lock() {
            *slot = Some((job.generation, image));
        }
        thread::sleep(method.pace().saturating_sub(started.elapsed()));
    }
}

/// The least time between images: a few a second for real images, which are hundreds of
/// kilobytes each, so a terminal (and an SSH link) keeps up and keys are not stuck behind them.
fn pace(protocol: ProtocolType) -> Duration {
    Duration::from_millis(match protocol {
        ProtocolType::Halfblocks => 66,
        ProtocolType::Kitty => 150,
        ProtocolType::Sixel | ProtocolType::Iterm2 => 250,
    })
}

/// An image id for Kitty graphics, one per view: each frame replaces the last under it, so
/// the terminal keeps one image, not one per frame.
fn next_kitty_id() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    // Away from small ids other programs in the terminal may use.
    0x5200_0000 | (std::process::id() & 0xffff) << 8 | (NEXT.fetch_add(1, Ordering::Relaxed) & 0xff)
}

/// Makes `job`'s frame into an image of at most its size in cells, keeping the page's shape.
/// Scaled down here with a smooth filter (the library's own scaling picks nearest pixels,
/// which breaks up text).
fn encode(picker: &Picker, kitty_id: u32, job: &Job) -> Option<Protocol> {
    let decoded = image::load_from_memory(&job.frame.data).ok()?;
    let font = picker.font_size();
    let (cell_w, cell_h) = (u32::from(font.width.max(1)), u32::from(font.height.max(1)));
    let (box_w, box_h) = (
        u32::from(job.size.width) * cell_w,
        u32::from(job.size.height) * cell_h,
    );
    let scale = (f64::from(box_w) / f64::from(decoded.width()))
        .min(f64::from(box_h) / f64::from(decoded.height()))
        .min(1.0);
    let width = ((f64::from(decoded.width()) * scale).floor() as u32).max(1);
    let height = ((f64::from(decoded.height()) * scale).floor() as u32).max(1);
    let cells = Size::new(
        width.div_ceil(cell_w).min(u32::from(job.size.width)) as u16,
        height.div_ceil(cell_h).min(u32::from(job.size.height)) as u16,
    );
    match picker.protocol_type() {
        // Half blocks scale to two pixels a cell themselves, smoothly.
        ProtocolType::Halfblocks => Halfblocks::new(decoded, cells)
            .ok()
            .map(Protocol::Halfblocks),
        protocol => {
            let scaled = scaled(decoded, width, height);
            if protocol == ProtocolType::Kitty {
                // Compressed (`o=z`): a page compresses several times over.
                Kitty::new(scaled, cells, kitty_id, false, true)
                    .ok()
                    .map(Protocol::Kitty)
            } else {
                picker.new_protocol(scaled, cells, Resize::Fit(None)).ok()
            }
        }
    }
}

fn scaled(image: DynamicImage, width: u32, height: u32) -> DynamicImage {
    if (image.width(), image.height()) == (width, height) {
        image
    } else {
        image.resize_exact(width, height, FilterType::Triangle)
    }
}

impl Drop for PixelView {
    fn drop(&mut self) {
        self.page.stop_frames();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect_with(vars: &[(&str, &str)]) -> Option<ProtocolType> {
        detect(|name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn the_protocol_comes_from_the_environment() {
        assert_eq!(
            detect_with(&[("TERM", "xterm-kitty")]),
            Some(ProtocolType::Kitty)
        );
        assert_eq!(
            detect_with(&[("TERM_PROGRAM", "WezTerm")]),
            Some(ProtocolType::Kitty)
        );
        assert_eq!(
            detect_with(&[("TERM_PROGRAM", "ghostty")]),
            Some(ProtocolType::Kitty)
        );
        assert_eq!(
            detect_with(&[("TERM_PROGRAM", "iTerm.app")]),
            Some(ProtocolType::Iterm2)
        );
        assert_eq!(
            detect_with(&[("WT_SESSION", "x")]),
            Some(ProtocolType::Sixel)
        );
        assert_eq!(detect_with(&[("TERM", "foot")]), Some(ProtocolType::Sixel));
        // Unknown terminals and tmux: half blocks.
        assert_eq!(detect_with(&[("TERM", "xterm-256color")]), None);
        assert_eq!(
            detect_with(&[("TERM", "xterm-kitty"), ("TMUX", "/tmp/tmux-1/default,1,0")]),
            None
        );
    }

    #[test]
    fn vte_from_0_80_draws_octants() {
        let vte = |v: &str| {
            let v = v.to_string();
            vte_draws_octants(move |name| (name == "VTE_VERSION").then(|| v.clone()))
        };
        assert!(vte("8001"));
        assert!(vte("8000"));
        assert!(!vte("7802"), "older VTE: half blocks");
        assert!(!vte("x"));
        assert!(!vte_draws_octants(|_| None));
    }

    #[test]
    fn graphics_settings_parse() {
        assert_eq!(Graphics::parse("sixel"), Some(Graphics::Sixel));
        assert_eq!(Graphics::parse("octants"), Some(Graphics::Octants));
        assert_eq!(Graphics::parse("auto"), Some(Graphics::Auto));
        assert_eq!(Graphics::parse("png"), None);
    }

    #[test]
    fn every_protocol_has_a_name() {
        for protocol in [
            ProtocolType::Halfblocks,
            ProtocolType::Sixel,
            ProtocolType::Kitty,
            ProtocolType::Iterm2,
        ] {
            assert!(!protocol_name(protocol).is_empty());
        }
    }
}
