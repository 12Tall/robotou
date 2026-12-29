use super::{icons, ime};
use crate::{app::App, modes::Mode, ui};
use cosmic_text::{
    Attrs, Buffer as Text, Color as Ink, Family, FontSystem, Metrics, Shaping, SwashCache,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
};
use robotou_core::{
    graphics::{Graphic, Raster},
    Hit,
};
use std::collections::HashMap;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) const BG: u32 = 0x10161f;
pub(super) const BAR: u32 = 0x1b2736;
const FG: u32 = 0xdbe6f3;
const PALETTE: [u32; 16] = [
    0x0b111b, 0xf77f82, 0x6cd9a9, 0xeac083, 0x72aff7, 0xc6a1f6, 0x72ccdc, 0xcedaea, 0x8194ab,
    0xff9a8d, 0x81eac1, 0xffd593, 0x86caff, 0xdfb6ff, 0x9de8f1, 0xf4f8ff,
];
fn rgb(c: Color, default: u32) -> u32 {
    match c {
        Color::Reset => default,
        Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
        Color::Indexed(i) if i >= 232 => 0x010101 * (8 + (i as u32 - 232) * 10),
        Color::Indexed(i) if i >= 16 => {
            let n = i - 16;
            let level = |i: u8| if i == 0 { 0 } else { 55 + 40 * i };
            u32::from_be_bytes([0, level(n / 36), level(n / 6 % 6), level(n % 6)])
        }
        Color::Indexed(i) => PALETTE[i as usize],
        other => {
            PALETTE[match other {
                Color::Black => 0,
                Color::Red => 1,
                Color::Green => 2,
                Color::Yellow => 3,
                Color::Blue => 4,
                Color::Magenta => 5,
                Color::Cyan => 6,
                Color::Gray => 7,
                Color::DarkGray => 8,
                Color::LightRed => 9,
                Color::LightGreen => 10,
                Color::LightYellow => 11,
                Color::LightBlue => 12,
                Color::LightMagenta => 13,
                Color::LightCyan => 14,
                _ => 15,
            }]
        }
    }
}
pub(super) fn blend(a: u32, b: u32, alpha: u8) -> u32 {
    let t = u32::from(alpha);
    let s = 255 - t;
    let mix = |mask| (((a & mask) * s + (b & mask) * t + mask) / 256) & mask;
    if t == 255 {
        b
    } else if t == 0 {
        a
    } else {
        mix(0xff00ff) | mix(0xff00)
    }
}
pub(super) struct Canvas<'a> {
    pixels: &'a mut [u32],
    background: Option<&'a [u32]>,
    backdrops: Vec<(Rect, Color, u8)>,
    width: usize,
    height: usize,
    cw: usize,
    ch: usize,
}
impl<'a> Canvas<'a> {
    pub(super) fn new(pixels: &'a mut [u32], width: usize, (cw, ch): (u16, u16)) -> Self {
        Self {
            background: None,
            backdrops: Vec::new(),
            height: pixels.len() / width,
            pixels,
            width,
            cw: cw as usize,
            ch: ch as usize,
        }
    }
    pub(super) fn with_background(mut self, pixels: Option<&'a [u32]>) -> Self {
        self.background = pixels.filter(|data| data.len() == self.pixels.len());
        self
    }
    pub(super) fn rect(&mut self, x: usize, y: usize, w: usize, h: usize, c: u32) {
        if x >= self.width {
            return;
        }
        for j in y..(y + h).min(self.height) {
            let i = j * self.width + x;
            self.pixels[i..i + w.min(self.width - x)].fill(c);
        }
    }
    pub(super) fn pixel(&mut self, x: usize, y: usize, c: u32, a: u8) {
        if x < self.width && y < self.height {
            let p = &mut self.pixels[y * self.width + x];
            *p = blend(*p, c, a);
        }
    }
    fn opacity(&self, col: u16, row: u16, color: Color) -> u8 {
        if self.background.is_some() {
            for &(area, tint, opacity) in &self.backdrops {
                if color == tint && area.contains((col, row).into()) {
                    return opacity;
                }
            }
        }
        255
    }

    // Sample the original wallpaper, never text or an earlier layer of the frame.
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32, opacity: u8) {
        let Some(wall) = self.background.filter(|_| opacity < 255) else {
            return self.rect(x, y, w, h, color);
        };
        let width = w.min(self.width.saturating_sub(x));
        if width == 0 {
            return;
        }
        for row in y..(y + h).min(self.height) {
            let start = row * self.width + x;
            let range = start..start + width;
            for (dst, src) in self.pixels[range.clone()].iter_mut().zip(&wall[range]) {
                *dst = blend(*src, color, opacity);
            }
        }
    }
    // Only replace the border cells and corner pixels. Glyphs, selections and mouse
    // coordinates inside the surface still belong to the terminal grid.
    fn round_surface(&mut self, grid: &Buffer, area: Rect, outline: bool) {
        let x = area.x as usize * self.cw;
        let y = area.y as usize * self.ch;
        let w = area.width as usize * self.cw;
        let h = area.height as usize * self.ch;
        let radius = if outline {
            self.cw
        } else {
            self.cw.div_ceil(2)
        }
        .min(self.ch / 2)
        .min(w / 2)
        .min(h / 2);
        if radius < 2 {
            return;
        }
        let cell = &grid[(area.x, area.y)];
        let outside = if area.height == 1 && area.x > grid.area.x {
            rgb(grid[(area.x - 1, area.y)].bg, BG)
        } else {
            BG
        };
        let fill = rgb(cell.bg, BG);
        let opacity = self.opacity(area.x, area.y, cell.bg);
        let outer_opacity = self.opacity(area.x, area.y, Color::Reset);
        let edge = if cell.modifier.contains(Modifier::DIM) {
            blend(fill, rgb(cell.fg, FG), 96)
        } else {
            rgb(cell.fg, FG)
        };
        let stroke = if outline { (radius / 6).max(1) } else { 0 };
        if outline {
            for top in [y, y + h - self.ch] {
                self.fill(x, top, w, self.ch, fill, opacity);
            }
            for left in [x, x + w - self.cw] {
                self.fill(left, y, self.cw, h, fill, opacity);
            }
            for top in [y, y + h - stroke] {
                self.rect(x, top, w, stroke, edge);
            }
            for left in [x, x + w - stroke] {
                self.rect(left, y, stroke, h, edge);
            }
        }
        for i in 0..radius {
            for j in 0..radius {
                let dx = (radius - i) as f32 - 0.5;
                let dy = (radius - j) as f32 - 0.5;
                let d = radius as f32 - dx.hypot(dy);
                let coverage = |v: f32| ((v + 0.5) * 255.0) as u8;
                for col in [x + i, x + w - 1 - i] {
                    for row in [y + j, y + h - 1 - j] {
                        let outside = if outside == BG && col < self.width && row < self.height {
                            self.background.map_or(BG, |wall| {
                                blend(wall[row * self.width + col], BG, outer_opacity)
                            })
                        } else {
                            outside
                        };
                        if outline {
                            let fill = self
                                .pixels
                                .get(row * self.width + col)
                                .copied()
                                .unwrap_or(fill);
                            let ink = blend(edge, fill, coverage(d - stroke as f32));
                            self.pixel(col, row, blend(outside, ink, coverage(d)), 255);
                        } else {
                            self.pixel(col, row, outside, 255 - coverage(d));
                        }
                    }
                }
            }
        }
    }
    // Keep the circle round even when grid cells are twice as tall as wide.
    fn commit(&mut self, x: usize, y: usize, tint: u32, node: robotou_core::graphics::CommitNode) {
        let unit = self.cw as f32;
        let radius = if node.head { 0.46 } else { 0.34 } * unit;
        let stroke = (unit / 6.).max(1.);
        for j in 0..self.ch {
            for i in 0..self.cw {
                let dx = i as f32 + 0.5 - unit * 0.5;
                let dy = j as f32 + 0.5 - self.ch as f32 * 0.5;
                let distance = (dx * dx + dy * dy).sqrt();
                let mut coverage = radius - distance;
                if node.head {
                    // A ring and a solid center, separated by a clear gap.
                    coverage = coverage
                        .min(distance - radius + stroke)
                        .max(unit * 0.14 - distance);
                }
                if distance >= radius {
                    if (node.above && dy < 0.) || (node.below && dy > 0.) {
                        coverage = coverage.max(stroke * 0.5 - dx.abs());
                    }
                    if (node.left && dx < 0.) || (node.right && dx > 0.) {
                        coverage = coverage.max(stroke * 0.5 - dy.abs());
                    }
                }
                self.pixel(
                    x + i,
                    y + j,
                    tint,
                    ((coverage + 0.5).clamp(0., 1.) * 255.) as u8,
                );
            }
        }
    }
    fn blocked(&self, menu: Option<Rect>, y: usize) -> std::ops::Range<usize> {
        menu.filter(|r| (r.y as usize * self.ch..r.bottom() as usize * self.ch).contains(&y))
            .map_or(0..0, |r| {
                r.x as usize * self.cw..r.right() as usize * self.cw
            })
    }
    fn raster(&mut self, area: Rect, width: u32, height: u32, pixels: &Raster, menu: Option<Rect>) {
        let (w, h) = (width as usize, height as usize);
        let (aw, ah) = (
            area.width as usize * self.cw,
            area.height as usize * self.ch,
        );
        let (bytes, channels, top, offset): (&[u8], usize, usize, usize) = match pixels {
            Raster::Photo(rgb) | Raster::ModalPhoto(rgb) => (rgb, 3, 0, ah.saturating_sub(h) / 2),
            Raster::Page { rgba, top, .. }
            | Raster::MemoBody { rgba, top }
            | Raster::MailBody { rgba, top } => (rgba, 4, *top as usize, 0),
        };
        let paper = match pixels {
            Raster::Page { dark: true, .. } => Some((BG, 118)),
            Raster::Page { dark: false, .. } => Some((0xffffff, 192)),
            Raster::MemoBody { .. } => Some((BG, 255)),
            Raster::MailBody { .. } => Some((0xffffff, 255)),
            _ => None,
        };
        let x = area.x as usize * self.cw + aw.saturating_sub(w) / 2;
        let y = area.y as usize * self.ch + offset;
        let count = w.min(aw).min(self.width.saturating_sub(x));
        if count == 0 {
            return;
        }
        for row in 0..ah
            .min(h.saturating_sub(top))
            .min(self.height.saturating_sub(y))
        {
            let blocked = self.blocked(menu, y + row);
            let start = (top + row) * w * channels;
            let dest = (y + row) * self.width + x;
            let src = &bytes[start..start + count * channels];
            for (i, p) in src.chunks_exact(channels).enumerate() {
                if !blocked.contains(&(x + i)) {
                    let ink = u32::from_be_bytes([0, p[0], p[1], p[2]]);
                    let dst = &mut self.pixels[dest + i];
                    *dst = if channels == 3 || p[3] == 255 {
                        ink
                    } else {
                        let base = paper.map_or(*dst, |(color, alpha)| {
                            self.background
                                .map_or(color, |wall| blend(wall[dest + i], color, alpha))
                        });
                        blend(base, ink, p[3])
                    };
                }
            }
        }
    }
    fn image(&mut self, area: Rect, w: usize, h: usize, bytes: &[u8], menu: Option<Rect>) {
        let x = area.x as usize * self.cw;
        let y = area.y as usize * self.ch;
        let dw = area.width as usize * self.cw;
        let dh = area.height as usize * self.ch;
        for j in 0..dh.min(self.height.saturating_sub(y)) {
            let row = j * h / dh * w;
            let blocked = self.blocked(menu, y + j);
            for i in 0..dw.min(self.width.saturating_sub(x)) {
                if blocked.contains(&(x + i)) {
                    continue;
                }
                let at = (row + i * w / dw) * 4;
                self.pixel(
                    x + i,
                    y + j,
                    u32::from_be_bytes([0, bytes[at], bytes[at + 1], bytes[at + 2]]),
                    bytes[at + 3],
                );
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Dot {
    x: u8,
    y: u8,
    alpha: u8,
}
pub(super) struct Painter {
    fonts: FontSystem,
    swash: SwashCache,
    text: Text,
    glyphs: HashMap<String, Vec<Dot>>,
    masks: HashMap<String, tiny_skia::Pixmap>,
    cw: usize,
    bytes: usize,
}
// Resolve both passes identically. The status rows have no synthetic bold
// overstrike: it closes counters in small digits and CJK glyphs.
fn cell_colors(fg: Color, bg: Color, base: u32, status: bool) -> (u32, u32) {
    if status && bg == Color::Gray {
        return (
            match fg {
                Color::Red => 0xff9299,
                Color::Blue => 0x88d5ff,
                Color::DarkGray => 0xa5bbcf,
                _ => 0xe8f1fb,
            },
            0x22354a,
        );
    }
    if status && bg == Color::Black {
        return (
            match fg {
                Color::DarkGray => 0xadbed0,
                Color::Gray => 0xdce7f5,
                _ => rgb(fg, FG),
            },
            0x101b29,
        );
    }
    (
        if bg == Color::Gray && fg == Color::Red {
            0x9a243f
        } else {
            rgb(fg, FG)
        },
        if bg == Color::DarkGray {
            0x2c3e55
        } else {
            rgb(bg, base)
        },
    )
}

impl Painter {
    pub(super) fn new() -> Self {
        let mut fonts = FontSystem::new();
        let text = Text::new(&mut fonts, Metrics::new(15., 18.));
        Self {
            fonts,
            text,
            swash: SwashCache::new(),
            glyphs: HashMap::new(),
            masks: HashMap::new(),
            cw: 0,
            bytes: 0,
        }
    }
    pub(super) fn glyph(
        &mut self,
        buf: &mut Canvas<'_>,
        s: &str,
        x: usize,
        y: usize,
        color: u32,
        bold: bool,
    ) {
        if s == " " || s.is_empty() {
            return;
        }
        if !self.glyphs.contains_key(s) {
            if self.bytes > 8 * 1024 * 1024 || self.glyphs.len() >= 4096 {
                self.glyphs.clear();
                self.bytes = 0;
                self.swash = SwashCache::new();
            }
            let w = buf.cw * s.width().clamp(1, 2);
            let mut dots = vec![];
            let mut line = self.text.borrow_with(&mut self.fonts);
            line.set_text(
                s,
                &Attrs::new().family(Family::Monospace),
                Shaping::Advanced,
            );
            line.shape_until_scroll(false);
            let dx = line
                .layout_runs()
                .next()
                .map_or(0, |run| ((w as f32 - run.line_w) / 2.).round() as i32);
            line.draw(
                &mut self.swash,
                Ink::rgb(255, 255, 255),
                |i, j, _, _, color| {
                    let i = i + dx;
                    if i >= 0 && j >= 0 && i < w as i32 && j < buf.ch as i32 {
                        dots.push(Dot {
                            x: i as u8,
                            y: j as u8,
                            alpha: color.a(),
                        });
                    }
                },
            );
            self.bytes += dots.capacity() * std::mem::size_of::<Dot>() + s.len();
            self.glyphs.insert(s.into(), dots);
        }
        for d in &self.glyphs[s] {
            let px = x + usize::from(d.x);
            let py = y + usize::from(d.y);
            buf.pixel(px, py, color, d.alpha);
            if bold && d.x as usize + 1 < buf.cw * 2 {
                buf.pixel(px + 1, py, color, d.alpha / 2);
            }
        }
    }
    fn shape(
        &mut self,
        buf: &mut Canvas<'_>,
        id: &str,
        x: usize,
        y: usize,
        tint: u32,
        graph: bool,
    ) {
        let key = if graph {
            format!("g{id}")
        } else {
            format!("{id}:{}", buf.ch)
        };
        let w = if graph { buf.cw } else { buf.ch - 2 };
        let h = if graph { buf.ch } else { w };
        let mask = self
            .masks
            .entry(key)
            .or_insert_with(|| icons::shape(id, w as u32, h as u32));
        for (i, p) in mask.pixels().iter().enumerate() {
            if p.alpha() != 0 {
                let tint = if id == "agent" {
                    let c = p.demultiply();
                    u32::from_be_bytes([0, c.red(), c.green(), c.blue()])
                } else {
                    tint
                };
                buf.pixel(x + i % w, y + i / w + usize::from(!graph), tint, p.alpha());
            }
        }
    }

    // A secondary surface borrows the font database, but changing its text size
    // must not discard the workspace's shaped glyphs or icon masks.
    pub(super) fn auxiliary<T>(&mut self, draw: impl FnOnce(&mut Self) -> T) -> T {
        let glyphs = std::mem::take(&mut self.glyphs);
        let masks = std::mem::take(&mut self.masks);
        let bytes = std::mem::take(&mut self.bytes);
        let cw = std::mem::take(&mut self.cw);
        let swash = std::mem::replace(&mut self.swash, SwashCache::new());
        let metrics = self.text.metrics();
        let out = draw(self);
        self.text.set_metrics(&mut self.fonts, metrics);
        self.swash = swash;
        self.cw = cw;
        self.bytes = bytes;
        self.masks = masks;
        self.glyphs = glyphs;
        out
    }

    pub(super) fn set_cell(&mut self, cw: usize, ch: usize) {
        if self.cw != cw {
            self.cw = cw;
            self.bytes = 0;
            self.glyphs.clear();
            self.masks.clear();
            self.swash = SwashCache::new();
            self.text
                .set_metrics(&mut self.fonts, Metrics::new(cw as f32 * 1.62, ch as f32));
        }
    }
    pub(super) fn draw(
        &mut self,
        mut buf: Canvas<'_>,
        grid: &Buffer,
        app: &App,
        scene: Vec<Graphic>,
        cursor: Option<ime::Layout<'_>>,
    ) {
        let (cw, ch) = (buf.cw, buf.ch);
        let area = grid.area;
        let plain = matches!(app.mode, Mode::Normal);
        let workspace = app.inline_image.is_none();
        let modal = app.modal.map(|_| ui::window_area(area, app).outer);
        let mut decor = HashMap::new();
        let mut nodes = HashMap::new();
        let mut images = vec![];
        let mut surfaces = Vec::new();
        let menu = if let Mode::Context(ctx) = &app.mode {
            Some(ctx.area(area))
        } else {
            app.notices
                .visible_area()
                .or_else(|| crate::tooltip::layout(area, app).map(|(rect, _)| rect))
        };
        if (plain || menu.is_some()) && workspace {
            for g in scene {
                match g {
                    Graphic::Backdrop {
                        area,
                        color,
                        opacity,
                    } if plain && modal.is_none() => {
                        buf.backdrops.push((area, color, opacity));
                    }
                    Graphic::Rounded { area, outline }
                        if plain
                            && modal.is_none()
                            && !area.is_empty()
                            && grid.area.intersection(area) == area
                            && !menu.is_some_and(|r| r.intersects(area)) =>
                    {
                        surfaces.push((area, outline));
                    }
                    Graphic::Icon {
                        x,
                        y,
                        symbol,
                        color,
                    } if (modal.is_none()
                        || (matches!(symbol, "♨" | "▤") && y + 2 >= grid.area.bottom())
                        || (matches!(
                            (app.modal, symbol),
                            (Some(crate::app::Launcher::Db), "⛁" | "▦")
                                | (
                                    Some(crate::app::Launcher::Otp),
                                    "⚷" | "▦" | "☁" | "▣" | "◇" | "⌂" | "✉" | "⛁"
                                )
                                | (Some(crate::app::Launcher::Mail), "✉")
                        ) && modal.is_some_and(|area| area.contains((x, y).into()))))
                        && grid.cell((x, y)).is_some_and(|c| c.symbol() == symbol) =>
                    {
                        let name = if symbol == "◆" { "agent" } else { symbol };
                        decor.insert((x, y), (name.to_owned(), rgb(color, FG), false));
                    }
                    Graphic::Graph {
                        x,
                        y,
                        glyph,
                        color,
                        node,
                    } if grid
                        .cell((x, y))
                        .is_some_and(|c| c.symbol().starts_with(glyph)) =>
                    {
                        if let Some(node) = node {
                            nodes.insert((x, y), (rgb(color, FG), node));
                        } else {
                            decor.insert((x, y), (glyph.to_string(), rgb(color, FG), true));
                        }
                    }
                    Graphic::Raster {
                        area: body,
                        pixels: Raster::MemoBody { .. },
                        ..
                    } => {
                        if app.modal == Some(crate::app::Launcher::Addon("memo"))
                            && modal.is_some_and(|rect| rect.intersection(body) == body)
                        {
                            images.push(g);
                        }
                    }
                    Graphic::Raster {
                        area: body,
                        pixels: Raster::MailBody { .. },
                        ..
                    } => {
                        if app.modal == Some(crate::app::Launcher::Mail)
                            && modal.is_some_and(|rect| rect.intersection(body) == body)
                        {
                            images.push(g);
                        }
                    }
                    Graphic::Raster {
                        area,
                        pixels: Raster::ModalPhoto(_),
                        ..
                    } => {
                        if modal.is_some_and(|rect| rect.intersection(area) == area) {
                            images.push(g);
                        }
                    }
                    Graphic::Image { .. } | Graphic::Raster { .. } if modal.is_none() => {
                        images.push(g)
                    }
                    _ => {}
                }
            }
        }
        // Full-height overlays can cover either launcher row. Keep their border and
        // text intact instead of drawing an icon from the underlying pointer map.
        if workspace && (plain || menu.is_some() || matches!(app.mode, Mode::Palette(_))) {
            for (r, hit) in &app.hitmap.entries {
                // Narrow launchers trim their left padding. Replace the
                // actual symbol, never the first letter of the caption.
                let x = r.x + u16::from(grid.cell((r.x, r.y)).is_some_and(|c| c.symbol() == " "));
                let id = match hit {
                    Hit::Launcher(id) => *id,
                    Hit::DockToggle(id)
                        if grid.cell((x, r.y)).is_some_and(|c| c.symbol() == "◇") =>
                    {
                        *id
                    }
                    Hit::AddonLauncher { addon, .. } => addon.as_str(),
                    _ => continue,
                };
                if let Some(tint) = accent(id) {
                    if let Some(cell) = grid.cell((x, r.y)) {
                        let ink = if cell.bg == Color::Cyan {
                            BG
                        } else if cell.fg == Color::DarkGray {
                            PALETTE[8]
                        } else {
                            tint
                        };
                        decor.insert((x, r.y), (id.to_owned(), ink, false));
                    }
                }
            }
            if let (Some(r), Some(launcher)) = (modal, app.modal) {
                let id = launcher.label();
                if let Some(tint) = accent(id) {
                    if r.width > 6 && plain {
                        decor.insert((r.x + 2, r.y), (id.into(), tint, false));
                    }
                }
            }
        }
        if let Some(rect) = menu {
            decor.retain(|&(x, y), _| !rect.intersects(Rect::new(x, y, 2, 1)));
            nodes.retain(|&(x, y), _| !rect.contains((x, y).into()));
        }
        // Photos keep their native pixels. Only the viewer margins show wallpaper.
        // Keep popups and sensitive dialogs opaque.
        if !plain || modal.is_some() {
            buf.background = None;
        }
        self.draw_cells(&mut buf, grid, |x, y| {
            decor.contains_key(&(x, y)) || nodes.contains_key(&(x, y))
        });
        for (area, outline) in surfaces {
            buf.round_surface(grid, area, outline);
        }
        if plain && workspace && modal.is_none() {
            // The Git dock can show hundreds of rows on a track just a few cells tall.
            // Draw the thumb at the exact position used for its pixel hit test.
            for (id, region) in &app.scrollbars_drawn {
                if *id != app.docks.git {
                    continue;
                }
                let track = region.bar.track;
                let x = usize::from(track.x) * cw;
                let thumb = region.bar.pixel_thumb(ch as u16);
                let (line, grip) = robotou_core::theme::scrollbar_styles(app.focused_id() == *id);
                for row in track.y..track.bottom() {
                    if menu.is_some_and(|r| r.contains((track.x, row).into())) {
                        continue;
                    }
                    let y = usize::from(row) * ch;
                    buf.rect(x, y, cw, ch, BG);
                    buf.rect(x + cw / 2, y, 1, ch, rgb(line.fg.unwrap_or_default(), FG));
                    let start = thumb.start.max(y);
                    let end = thumb.end.min(y + ch);
                    if start < end {
                        buf.rect(
                            x,
                            start,
                            cw,
                            end - start,
                            rgb(grip.fg.unwrap_or_default(), FG),
                        );
                    }
                }
            }
        }
        for ((col, row), (id, color, graph)) in decor {
            self.shape(
                &mut buf,
                &id,
                col as usize * cw,
                row as usize * ch,
                color,
                graph,
            );
        }
        for ((col, row), (tint, node)) in nodes {
            buf.commit(col as usize * cw, row as usize * ch, tint, node);
        }
        for image in images {
            match image {
                Graphic::Image {
                    area,
                    width,
                    height,
                    rgba,
                } => buf.image(area, width as usize, height as usize, &rgba, menu),
                Graphic::Raster {
                    area,
                    width,
                    height,
                    pixels,
                } => buf.raster(area, width, height, &pixels, menu),
                _ => {}
            }
        }
        if plain {
            if let (Some(rect), Some(pane)) =
                (modal, app.modal_pane().and_then(|id| app.panes.get(&id)))
            {
                let x = (rect.x as usize + 2) * cw;
                let y = rect.y as usize * ch;
                if pane.launcher_badge().is_some_and(|n| n > 0) {
                    buf.rect(x + ch - 5, y, 5, 5, 0xff7762);
                }
                if let Some(percent) = pane.countdown_percent() {
                    buf.rect(
                        x,
                        y + ch - 2,
                        ch * percent as usize / 100,
                        2,
                        if percent < 15 { 0xff7762 } else { 0x59e4ae },
                    );
                }
            }
        }
        if let Some(img) = app.inline_image.as_ref().and_then(|v| v.desktop_image()) {
            let (width, height, rgb) = img;
            buf.raster(
                Rect::new(0, 1, area.width, area.height.saturating_sub(2)),
                width,
                height,
                &Raster::Photo(rgb),
                None,
            );
        }
        if let Some(cursor) = cursor {
            self.draw_input(&mut buf, cursor);
        }
    }

    pub(super) fn draw_cells(
        &mut self,
        buf: &mut Canvas<'_>,
        grid: &Buffer,
        skip: impl Fn(u16, u16) -> bool,
    ) {
        let (cw, ch) = (buf.cw, buf.ch);
        self.set_cell(cw, ch);
        let area = grid.area;
        if let Some(background) = buf.background {
            buf.pixels.copy_from_slice(background);
        } else {
            buf.pixels.fill(BG);
        }
        for row in 0..area.height {
            let y = row as usize * ch;
            let base = if row == 0 || row + 2 >= area.height {
                BAR
            } else {
                BG
            };
            if base != BG {
                buf.rect(0, y, buf.width, ch, base);
            }
            // A wide glyph owns its trailing cells. Ratatui can leave the
            // paragraph's background there, even under a differently styled span.
            let mut painted_until = 0;
            for col in 0..area.width {
                if col < painted_until {
                    continue;
                }
                let c = &grid[(col, row)];
                let cells = if c.symbol().len() == 1 {
                    1
                } else {
                    c.symbol().width().max(1)
                };
                painted_until = col.saturating_add(cells as u16);
                let x = col as usize * cw;
                let (mut fg, mut bg) = cell_colors(c.fg, c.bg, base, row + 2 >= area.height);
                if c.modifier.contains(Modifier::REVERSED) {
                    std::mem::swap(&mut fg, &mut bg)
                }
                if c.modifier.contains(Modifier::DIM) {
                    fg = blend(bg, fg, 150)
                }
                if c.bg == crate::ui::NOTICE_BG && c.modifier.contains(Modifier::BOLD) {
                    let first = col == 0 || grid[(col - 1, row)].bg != crate::ui::NOTICE_BG;
                    let last =
                        col + 1 >= area.width || grid[(col + 1, row)].bg != crate::ui::NOTICE_BG;
                    let radius = (cw / 2).min(ch / 3);
                    for dy in 1..ch.saturating_sub(1) {
                        let edge = dy.min(ch - 1 - dy);
                        let inset = radius.saturating_sub(edge);
                        let left = if first { inset } else { 0 };
                        let right = if last { inset } else { 0 };
                        buf.rect(x + left, y + dy, cw.saturating_sub(left + right), 1, bg);
                    }
                } else {
                    let opacity = if c.modifier.contains(Modifier::REVERSED) {
                        255
                    } else {
                        buf.opacity(col, row, c.bg)
                    };
                    if bg != base || opacity < 255 {
                        buf.fill(x, y, cw * cells, ch, bg, opacity);
                    }
                }
                if c.modifier.contains(Modifier::UNDERLINED) {
                    buf.rect(x, y + ch - 2, cw * cells, 1, fg);
                }
                if c.modifier.contains(Modifier::CROSSED_OUT) {
                    buf.rect(x, y + ch / 2, cw * cells, 1, fg);
                }
            }
        }
        for row in 0..area.height {
            for col in 0..area.width {
                let c = &grid[(col, row)];
                if c.modifier.contains(Modifier::HIDDEN) || c.symbol() == " " || skip(col, row) {
                    continue;
                }
                let (mut fg, bg) = cell_colors(c.fg, c.bg, BG, row + 2 >= area.height);
                if c.modifier.contains(Modifier::REVERSED) {
                    fg = bg
                }
                if c.modifier.contains(Modifier::DIM) {
                    fg = blend(bg, fg, 150)
                }
                let (x, y) = (col as usize * cw, row as usize * ch);
                match c.symbol() {
                    "│" => buf.rect(x + cw / 2, y, 1, ch, fg),
                    "─" => buf.rect(x, y + ch / 2, cw, 1, fg),
                    "▀" => buf.rect(x, y, cw, ch / 2, fg),
                    "█" => buf.rect(x, y, cw, ch, fg),
                    s => self.glyph(
                        buf,
                        s,
                        x,
                        y,
                        fg,
                        row + 2 < area.height && c.modifier.contains(Modifier::BOLD),
                    ),
                }
            }
        }
    }

    pub(super) fn draw_input(&mut self, buf: &mut Canvas<'_>, cursor: ime::Layout<'_>) {
        let (cw, ch) = (buf.cw, buf.ch);
        let y = usize::from(cursor.anchor.y) * ch;
        let mut col = usize::from(cursor.start);
        for g in cursor.text.graphemes(true) {
            let width = ime::cells(g);
            if (col + width) * cw > buf.width {
                break;
            }
            let x = col * cw;
            let selected = cursor.selection.contains(&(col as u16));
            let bg = if selected { 0x365e87 } else { 0x233c56 };
            buf.rect(x, y, width * cw, ch, bg);
            self.glyph(buf, g, x, y, FG, false);
            buf.rect(x, y + ch - 1, width * cw, 1, 0x91dbff);
            col += width;
        }
        if cursor.show_caret {
            buf.rect(usize::from(cursor.anchor.x) * cw, y, 2, ch, 0x91dbff);
        }
    }
}
fn accent(id: &str) -> Option<u32> {
    Some(match id {
        "term" => 0x7fecbd,
        "agent" => 0xcc9ffe,
        "git" => 0xf69674,
        "files" => 0xe6bb61,
        "db" => 0xb4a2ff,
        "settings" => 0xb7c6d6,
        "calendar" => 0xff967e,
        "todo" => 0x63dfb2,
        "mail" => 0x72bfff,
        "otp" => 0xd5adff,
        "quark" | "cloud" => 0x85dcfd,
        "history" => 0xffab72,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn agent_frame_rounds_the_border_without_overwriting_the_draft() {
        let area = Rect::new(1, 1, 6, 4);
        let mut grid = Buffer::empty(Rect::new(0, 0, 8, 6));
        grid.set_style(
            area,
            ratatui::style::Style::default()
                .fg(Color::Cyan)
                .bg(Color::Black),
        );
        let mut pixels = vec![FG; 64 * 96];
        Canvas::new(&mut pixels, 64, (8, 16)).round_surface(&grid, area, true);
        let at = |x: usize, y: usize| pixels[y * 64 + x];
        assert_eq!(at(7, 16), FG);
        assert_eq!(at(8, 16), BG);
        assert_eq!(at(30, 16), rgb(Color::Cyan, FG));
        assert_eq!(at(30, 17), rgb(Color::Black, BG));
        assert_eq!(at(16, 32), FG);
        assert_eq!(at(55, 79), BG);
        Canvas::new(&mut pixels, 64, (8, 16)).round_surface(&grid, area, false);
        assert_eq!(pixels[32 * 64 + 16], FG);
    }

    #[test]
    fn head_marker_is_round_and_stops_at_its_tip() {
        let mut pixels = vec![BG; 9 * 18];
        Canvas::new(&mut pixels, 9, (9, 18)).commit(
            0,
            0,
            FG,
            robotou_core::graphics::CommitNode {
                head: true,
                below: true,
                ..Default::default()
            },
        );
        assert_eq!(pixels[4], BG);
        assert_ne!(pixels[17 * 9 + 4], BG);
        assert_ne!(pixels[9 * 9 + 4], BG);
        assert_ne!(pixels[9 * 9], BG);
        assert_eq!(pixels[3 * 9 + 4], BG);
    }

    #[test]
    fn preedit_marks_the_selected_cells_and_keeps_the_caret_at_the_anchor() {
        let mut painter = Painter::new();
        painter.set_cell(9, 18);
        let mut pixels = vec![BG; 90 * 18];
        let mut canvas = Canvas::new(&mut pixels, 90, (9, 18));
        let input = ime::Preedit::new("中a\u{304}文".into(), Some((3, 6)));
        let cursor = input.layout(ratatui::layout::Position::new(9, 0), 10);
        painter.draw_input(&mut canvas, cursor);
        assert!(painter.glyphs.contains_key("a\u{304}"));
        assert!(pixels[..45].iter().all(|&p| p == BG));
        assert_eq!(pixels[45], 0x233c56);
        assert_eq!(pixels[63], 0x91dbff);
        assert_eq!(pixels[66], 0x365e87);
        assert_eq!(pixels[72], 0x233c56);
        assert!(pixels[90 * 17 + 45..].iter().all(|&p| p == 0x91dbff));
    }

    #[test]
    fn auxiliary_surface_preserves_workspace_glyph_cache() {
        let mut painter = Painter::new();
        painter.set_cell(12, 24);
        let mut pixels = vec![0; 24 * 24];
        painter.glyph(
            &mut Canvas::new(&mut pixels, 24, (12, 24)),
            "A",
            0,
            0,
            FG,
            false,
        );
        let before = (
            painter.bytes,
            painter.text.metrics(),
            painter.glyphs["A"].as_ptr(),
        );
        painter.auxiliary(|p| {
            p.set_cell(7, 14);
            p.glyph(
                &mut Canvas::new(&mut pixels, 24, (7, 14)),
                "B",
                0,
                0,
                FG,
                false,
            );
            p.set_cell(9, 18);
        });
        assert_eq!(painter.cw, 12);
        assert_eq!(
            before,
            (
                painter.bytes,
                painter.text.metrics(),
                painter.glyphs["A"].as_ptr()
            )
        );
    }

    #[test]
    fn notice_card_and_its_menu_occlude_images_until_dismissed() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = App::new_default();
        let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
        let mut painter = Painter::new();
        let mut paint = |app: &mut App| {
            terminal.draw(|f| ui::render(f, app)).unwrap();
            let grid = terminal.backend().buffer();
            let mut pixels = vec![0; 630 * 360];
            let image = Graphic::Image {
                area: grid.area,
                width: 1,
                height: 1,
                rgba: Arc::from([1, 2, 3, 255]),
            };
            painter.draw(
                Canvas::new(&mut pixels, 630, (9, 18)),
                grid,
                app,
                vec![image],
                None,
            );
            pixels
        };
        app.alert("save failed");
        let pixels = paint(&mut app);
        let card = app.notices.visible_area().unwrap();
        let check = |pixels: &[u32], rect: Rect| {
            for row in pixels
                .chunks(630)
                .skip(rect.y as usize * 18)
                .take(rect.height as usize * 18)
            {
                assert!(!row[rect.x as usize * 9..rect.right() as usize * 9].contains(&0x010203));
            }
        };
        check(&pixels, card);
        assert_eq!(pixels[card.y as usize * 18 * 630], 0x010203);
        let now = std::time::Instant::now();
        app.pointer_moved((card.x, card.y), now);
        assert!(!app.hover_tick(now + crate::tooltip::REST));
        check(&paint(&mut app), card);
        assert!(app.click_notice(card.x, card.y));
        let pixels = paint(&mut app);
        let Mode::Context(menu) = &app.mode else {
            panic!("missing notification menu")
        };
        check(&pixels, menu.area(app.screen));
        app.handle_key(ratatui::crossterm::event::KeyCode::Esc.into());
        paint(&mut app);
        assert!(app.click_notice(card.right() - 2, card.y));
        assert!(paint(&mut app).iter().all(|p| *p == 0x010203));
    }

    #[test]
    fn photo_preserves_native_pixels_in_an_offset_pane_and_clips_the_menu() {
        let mut frame = vec![0; 12 * 12];
        let mut canvas = Canvas::new(&mut frame, 12, (2, 2));
        let pixels = Raster::Photo(Arc::new(vec![255, 0, 0, 0, 255, 0]));
        canvas.raster(
            Rect::new(1, 1, 4, 4),
            2,
            1,
            &pixels,
            Some(Rect::new(3, 2, 1, 1)),
        );
        assert_eq!(frame[5 * 12 + 5], 0xff0000);
        assert_eq!(frame.iter().filter(|v| **v != 0).count(), 1);
    }
    #[test]
    fn agent_composer_and_rounded_padding_share_a_tint_but_controls_stay_solid() {
        let mut grid = Buffer::empty(Rect::new(0, 0, 9, 10));
        let area = Rect::new(1, 1, 7, 7);
        let input = Rect::new(1, 3, 7, 5);
        let tint = Color::Rgb(11, 16, 25);
        grid.set_style(
            input,
            ratatui::style::Style::default().bg(tint).fg(Color::Cyan),
        );
        grid[(3, 4)].set_bg(Color::Cyan);
        grid[(4, 4)].set_style(ratatui::style::Style::default().add_modifier(Modifier::REVERSED));
        let mut pixels = vec![0; 72 * 160];
        let wallpaper = vec![0x808080; pixels.len()];
        let mut canvas = Canvas::new(&mut pixels, 72, (8, 16)).with_background(Some(&wallpaper));
        canvas.backdrops = vec![(area, Color::Reset, 116), (input, tint, 148)];
        Painter::new().draw_cells(&mut canvas, &grid, |_, _| false);
        canvas.round_surface(&grid, input, true);
        let at = |x: usize, y: usize| pixels[y * 72 + x];
        assert_eq!(at(0, 32), wallpaper[0]);
        assert_eq!(at(10, 32), blend(wallpaper[0], BG, 116));
        assert_eq!(at(8, 48), at(10, 32));
        assert_eq!(at(16, 65), blend(wallpaper[0], rgb(tint, BG), 148));
        assert_eq!(at(16, 49), at(16, 65));
        assert_eq!(at(16, 48), rgb(Color::Cyan, FG));
        assert_eq!(at(24, 65), rgb(Color::Cyan, FG));
        assert_eq!(at(32, 65), rgb(Color::Cyan, FG));
    }

    #[test]
    fn paper_blends_under_ink_without_changing_photos_or_private_readers() {
        let rgba = Arc::new(vec![0, 0, 0, 0, 255, 255, 255, 255, 20, 30, 40, 128]);
        let wall = [0x7090af; 3];
        let draw = |raster, wallpaper: bool| {
            let mut pixels = [0; 3];
            Canvas::new(&mut pixels, 3, (1, 1))
                .with_background(wallpaper.then_some(&wall))
                .raster(Rect::new(0, 0, 3, 1), 3, 1, &raster, None);
            pixels
        };
        for (dark, color, opacity) in [(true, BG, 118), (false, 0xffffff, 192)] {
            let page = Raster::Page {
                rgba: rgba.clone(),
                top: 0,
                dark,
            };
            let paper = blend(wall[0], color, opacity);
            assert_eq!(
                draw(page.clone(), true),
                [paper, 0xffffff, blend(paper, 0x141e28, 128)]
            );
            assert_eq!(draw(page, false)[0], color);
        }
        assert_eq!(
            draw(
                Raster::MemoBody {
                    rgba: rgba.clone(),
                    top: 0
                },
                true
            )[0],
            BG
        );
        assert_eq!(draw(Raster::MailBody { rgba, top: 0 }, true)[0], 0xffffff);
    }

    #[test]
    fn document_skips_scrolled_rows_and_preserves_partial_last_row() {
        let mut frame = vec![0; 4 * 6];
        let mut canvas = Canvas::new(&mut frame, 4, (2, 2));
        let pixels = Raster::Page {
            rgba: Arc::new(vec![0, 0, 255, 255, 0, 255, 0, 255]),
            top: 1,
            dark: true,
        };
        canvas.raster(Rect::new(1, 1, 1, 2), 1, 2, &pixels, None);
        assert_eq!(frame[2 * 4 + 2], 0xff00);
        assert_eq!(frame.iter().filter(|v| **v != 0).count(), 1);
    }
}
