//! The menu row and the native window share a single physical pointer map.
use super::paint::{Canvas, Painter, BAR};
use robotou_core::i18n::tr;
use std::{
    ops::Range,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthChar;
use winit::{
    dpi::PhysicalPosition,
    event::{ElementState, MouseButton},
    window::{CursorIcon, ResizeDirection, Window},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Heart {
    pub index: usize,
    pub count: u32,
    pub highlight: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Like(usize),
    Dislike(usize),
    Minimize,
    Maximize,
    Close,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Target {
    #[default]
    Client,
    Move,
    Edge(ResizeDirection),
    Control(Action),
}

const BUTTONS: [Action; 3] = [Action::Minimize, Action::Maximize, Action::Close];

#[derive(Default)]
pub(super) struct Bar {
    logo: image::RgbaImage,
    heart: Option<Heart>,
    width: usize,
    height: usize,
    button: usize,
    edge: usize,
    drag: Range<usize>,
    pub padding: usize,
    pos: PhysicalPosition<f64>,
    hover: Target,
    pressed: Option<Action>,
    last: Option<(Instant, PhysicalPosition<f64>)>,
}

impl Bar {
    pub fn layout(
        &mut self,
        width: usize,
        cell: (u16, u16),
        scale: f64,
        heart: Option<Heart>,
    ) -> u16 {
        self.width = width;
        self.button = ((36. * scale).round() as usize).min(width / 6);
        self.edge = (4. * scale).round() as usize;
        self.height = ((32. * scale).round() as usize).max(cell.1 as usize);
        self.padding = self.height - cell.1 as usize;
        self.heart = heart;
        if matches!(
            self.hover,
            Target::Control(Action::Like(_) | Action::Dislike(_))
        ) {
            self.hover =
                if self.pos.x < self.start() as f64 && self.heart.is_some() && self.button > 0 {
                    self.interior(self.pos.x as usize, self.pos.y as usize)
                } else {
                    Target::Client
                };
        }
        (self.width - self.controls_start() + self.edge).div_ceil(cell.0 as usize) as u16
    }

    fn controls_start(&self) -> usize {
        self.start() - 2 * self.button * usize::from(self.heart.is_some())
    }

    pub fn background_tip(&self, painter: &mut Painter, pixels: &mut [u32], cell: (u16, u16)) {
        let Some(heart) = self.heart else { return };
        let (center, label) = match self.hover {
            Target::Control(Action::Like(_)) => (
                self.start() - self.button / 2,
                format!("{}  ·  {}", tr("Like this picture"), heart.count),
            ),
            Target::Control(Action::Dislike(_)) => (
                self.controls_start() + self.button / 2,
                tr("Dislike and hide this picture").to_string(),
            ),
            _ => return,
        };
        let (cw, ch) = (usize::from(cell.0), usize::from(cell.1));
        let width = (unicode_width::UnicodeWidthStr::width(label.as_str()) + 2) * cw;
        if width > self.width || self.width * (self.height + ch + 8) > pixels.len() {
            return;
        }
        let left = center.saturating_sub(width / 2).min(self.width - width);
        let mut buf = Canvas::new(pixels, self.width, cell);
        buf.rect(left, self.height + 2, width, ch + 6, 0x503848);
        buf.rect(left + 1, self.height + 3, width - 2, ch + 4, 0x282434);
        let mut x = left + cw;
        for c in label.chars() {
            painter.glyph(
                &mut buf,
                c.encode_utf8(&mut [0; 4]),
                x,
                self.height + 5,
                0xffcad7,
                false,
            );
            x += cw * c.width().unwrap_or(1);
        }
    }

    fn start(&self) -> usize {
        self.width.saturating_sub(self.button * 3)
    }

    pub fn paint(&mut self, pixels: &mut [u32], cell: (u16, u16), drag: Range<u16>) {
        let (cw, ch) = (cell.0 as usize, cell.1 as usize);
        self.drag = drag.start as usize * cw..drag.end as usize * cw;
        if self.height * self.width > pixels.len() || self.button < 6 {
            return;
        }
        // The grid starts after the extra caption padding. Center only its first row.
        let middle = self.padding / 2;
        pixels.copy_within(
            self.padding * self.width..self.height * self.width,
            middle * self.width,
        );
        pixels[..middle * self.width].fill(BAR);
        pixels[(middle + ch) * self.width..self.height * self.width].fill(BAR);
        let icon = (self.height * 7 / 8).min(self.button - 2);
        if self.logo.width() != icon as u32 {
            let source =
                image::load_from_memory(include_bytes!("../../../../assets/icon/robotou-48.png"))
                    .expect("bundled Robotou icon");
            self.logo = source
                .resize_exact(
                    icon as u32,
                    icon as u32,
                    image::imageops::FilterType::Lanczos3,
                )
                .into_rgba8();
        }
        let mut buf = Canvas::new(pixels, self.width, cell);
        let start = self.start();
        buf.rect(start, 0, self.button * 3, self.height, BAR);
        buf.rect(
            start.saturating_sub(2),
            self.height / 4,
            1,
            self.height / 2,
            0x384b60,
        );
        if let Some(heart) = self.heart {
            let x = self.controls_start();
            let avoid = Action::Dislike(heart.index);
            let hot = self.hover == Target::Control(avoid);
            let pressed = self.pressed == Some(avoid);
            let inset = self.height / 8;
            buf.rect(x, 0, self.button, self.height, BAR);
            if hot {
                buf.rect(
                    x + 2,
                    inset,
                    self.button - 5,
                    self.height - 2 * inset,
                    if pressed { 0x813645 } else { 0x503342 },
                );
            }
            let size = (icon * 3 / 4).max(4);
            draw_exclude(
                &mut buf,
                x + (self.button - size) / 2,
                (self.height - size) / 2 + usize::from(pressed),
                size,
                if hot { 0xff948a } else { 0xb3bfd1 },
            );
            let x = x + self.button;
            let action = Action::Like(heart.index);
            let hover = self.hover == Target::Control(action);
            let down = self.pressed == Some(action);
            let inset = self.height / 8;
            buf.rect(x, 0, self.button.saturating_sub(2), self.height, BAR);
            if hover || heart.highlight {
                buf.rect(
                    x + 2,
                    inset,
                    self.button - 5,
                    self.height - 2 * inset,
                    if down { 0x75354a } else { 0x483047 },
                );
            }
            let size = (icon * 3 / 4).max(4);
            let color = if hover || heart.highlight {
                0xffb3cb
            } else if heart.count > 0 {
                0xff739b
            } else {
                0xe0b8ce
            };
            draw_heart(
                &mut buf,
                x + (self.button - size) / 2,
                (self.height - size) / 2 + usize::from(down),
                size,
                color,
                heart.count > 0,
            );
        }
        for (i, action) in BUTTONS.into_iter().enumerate() {
            let x = start + i * self.button;
            if self.hover == Target::Control(action) {
                let down = self.pressed == Some(action);
                let close = action == Action::Close;
                let color = match (close, down) {
                    (true, true) => 0x9f384d,
                    (true, false) => 0x743345,
                    (false, true) => 0x36556a,
                    (false, false) => 0x284254,
                };
                let inset = self.height / 8;
                buf.rect(
                    x + 2,
                    inset,
                    self.button - 4,
                    self.height - 2 * inset,
                    color,
                );
            }
            let left = x + (self.button - icon) / 2;
            let top = (self.height - icon) / 2 + usize::from(self.pressed == Some(action));
            draw_control(&mut buf, &self.logo, left, top, action);
        }
    }

    fn target(&self, x: usize, y: usize, h: usize, maximized: bool) -> Target {
        if x >= self.width || y >= h || self.button == 0 {
            return Target::Client;
        }
        if !maximized {
            use ResizeDirection::*;
            let edge = match (
                x < self.edge,
                x + self.edge >= self.width,
                y < self.edge,
                y + self.edge >= h,
            ) {
                (true, _, true, _) => NorthWest,
                (_, true, true, _) => NorthEast,
                (true, _, _, true) => SouthWest,
                (_, true, _, true) => SouthEast,
                (true, _, _, _) => West,
                (_, true, _, _) => East,
                (_, _, true, _) => North,
                (_, _, _, true) => South,
                _ => return self.interior(x, y),
            };
            return Target::Edge(edge);
        }
        self.interior(x, y)
    }

    fn interior(&self, x: usize, y: usize) -> Target {
        if y >= self.height {
            return Target::Client;
        }
        if x >= self.start() {
            return Target::Control(BUTTONS[(x - self.start()) / self.button]);
        }
        if let Some(heart) = self.heart {
            if x >= self.start() - self.button {
                return Target::Control(Action::Like(heart.index));
            }
            if x >= self.controls_start() {
                return Target::Control(Action::Dislike(heart.index));
            }
        }
        if self.drag.contains(&x) {
            Target::Move
        } else {
            Target::Client
        }
    }

    pub fn motion(
        &mut self,
        win: &Window,
        pos: PhysicalPosition<f64>,
        client_owns_pointer: bool,
    ) -> bool {
        self.pos = pos;
        let target = if client_owns_pointer {
            Target::Client
        } else {
            self.target(
                pos.x as usize,
                pos.y as usize,
                win.inner_size().height as usize,
                win.is_maximized(),
            )
        };
        if self.hover != target {
            self.hover = target;
            win.set_cursor(match target {
                Target::Edge(dir) => CursorIcon::from(dir),
                Target::Control(_) => CursorIcon::Pointer,
                _ => CursorIcon::Default,
            });
            win.request_redraw();
        }
        self.captures_pointer()
    }

    pub fn captures_pointer(&self) -> bool {
        self.hover != Target::Client || self.pressed.is_some()
    }

    pub fn reset(&mut self, win: &Window) {
        self.hover = Target::Client;
        self.pressed = None;
        self.last = None;
        win.set_cursor(CursorIcon::Default);
        win.request_redraw();
    }

    pub fn click(
        &mut self,
        win: &Window,
        button: MouseButton,
        state: ElementState,
    ) -> (bool, Option<Action>) {
        let down = state == ElementState::Pressed;
        if button == MouseButton::Left && !down {
            if let Some(pressed) = self.pressed.take() {
                win.request_redraw();
                return (
                    true,
                    (self.hover == Target::Control(pressed)).then_some(pressed),
                );
            }
        }
        // After a slide change the pointer may still be over a control,
        // even when there was no intervening motion event.
        if down
            && self.hover == Target::Client
            && self.heart.is_some()
            && self.button > 0
            && self.pos.x < self.start() as f64
        {
            let target = self.interior(self.pos.x as usize, self.pos.y as usize);
            if matches!(
                target,
                Target::Control(Action::Like(_) | Action::Dislike(_))
            ) {
                self.hover = target;
            }
        }
        if self.hover == Target::Client {
            if down {
                self.last = None;
            }
            return (false, None);
        }
        if down && button == MouseButton::Right && self.hover == Target::Move {
            win.show_window_menu(self.pos);
        }
        if down && button == MouseButton::Left {
            let last = self.last.take();
            match self.hover {
                Target::Control(a) => {
                    self.pressed = Some(a);
                    win.request_redraw();
                }
                Target::Move => {
                    let radius = 5. * win.scale_factor();
                    if last.is_some_and(|(when, p)| {
                        when.elapsed() < Duration::from_millis(400)
                            && (p.x - self.pos.x).abs() <= radius
                            && (p.y - self.pos.y).abs() <= radius
                    }) {
                        return (true, Some(Action::Maximize));
                    }
                    self.last = Some((Instant::now(), self.pos));
                    let _ = win.drag_window();
                }
                Target::Edge(dir) => {
                    let _ = win.drag_resize_window(dir);
                }
                Target::Client => {}
            }
        }
        (true, None)
    }
}

// A slashed circle stays distinct from both the heart and the window close button.
fn draw_exclude(buf: &mut Canvas<'_>, left: usize, top: usize, size: usize, color: u32) {
    let mid = size as f32 / 2.;
    let radius = mid * 0.75;
    let half_stroke = (mid * 0.09).max(0.7);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - mid;
            let dy = y as f32 + 0.5 - mid;
            let d = dx.hypot(dy) - radius;
            let slash = ((dx - dy).abs() * std::f32::consts::FRAC_1_SQRT_2).max(d);
            let alpha = ((half_stroke + 0.5 - d.abs().min(slash)).clamp(0., 1.) * 255.) as u8;
            if alpha > 0 {
                buf.pixel(left + x, top + y, color, alpha);
            }
        }
    }
}

// Two lobes with tangent sides meeting at the tip. Use a signed distance
// in physical pixels for anti-aliased outlines at fractional display scales.
fn draw_heart(
    buf: &mut Canvas<'_>,
    left: usize,
    top: usize,
    size: usize,
    color: u32,
    filled: bool,
) {
    let scale = size as f32 / 1.35;
    for j in 0..size {
        for i in 0..size {
            let x = ((i as f32 + 0.5) / size as f32 - 0.5).abs() * 1.35;
            let y = 0.55 + (0.5 - (j as f32 + 0.5) / size as f32) * 1.35;
            let distance = if x + y > 1.0 {
                (x - 0.25).hypot(y - 0.75) - 0.5 * std::f32::consts::FRAC_1_SQRT_2
            } else {
                let side = if x + y > 0. {
                    (x - y).abs() * std::f32::consts::FRAC_1_SQRT_2
                } else {
                    x.hypot(y)
                };
                x.hypot(y - 1.).min(side) * (x - y).signum()
            } * scale;
            let edge = if filled {
                distance
            } else {
                distance.max(-distance - (size as f32 * 0.085).max(1.25))
            };
            let alpha = ((0.5 - edge).clamp(0., 1.) * 255.) as u8;
            if alpha > 0 {
                buf.pixel(left + i, top + j, color, alpha);
            }
        }
    }
}

// Reuse the same crown on both buttons. The soil rim hides the base of the leaves.
fn draw_control(buf: &mut Canvas<'_>, logo: &image::RgbaImage, x: usize, y: usize, action: Action) {
    let size = logo.width() as usize;
    let ground = size * 3 / 4;
    if action != Action::Close {
        let planted = action == Action::Minimize;
        let rows = if planted { size * 3 / 8 } else { size };
        let offset = if planted { ground - rows } else { 0 };
        for (i, j, pixel) in logo.enumerate_pixels().take(size * rows) {
            let [r, g, b, a] = pixel.0;
            buf.pixel(
                x + i as usize,
                y + offset + j as usize,
                u32::from_be_bytes([0, r, g, b]),
                a,
            );
        }
        if !planted {
            return;
        }
    }
    // Draw in normalized coordinates so the pit and cross stay sharp at fractional DPI.
    for j in 0..size {
        for i in 0..size {
            let dx = (i as f32 + 0.5) / size as f32 - 0.5;
            let dy = (j as f32 + 0.5) / size as f32;
            let radius = (dx / 0.38).powi(2) + ((dy - 0.79) / 0.115).powi(2);
            let ink = if action == Action::Close
                && dx.abs().max((dy - 0.38).abs()) < 0.22
                && (dx.abs() - (dy - 0.38).abs()).abs() < 0.06
            {
                0xff8881
            } else if radius < 0.52 && action == Action::Close {
                0x100f16
            } else if radius < 1.0 {
                if dy < 0.76 {
                    0xe5ad70
                } else if dy < 0.84 {
                    0xad6c40
                } else {
                    0x794633
                }
            } else {
                continue;
            };
            buf.pixel(x + i, y + j, ink, 255);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_art_and_pointer_targets_scale_together() {
        for (scale, cell) in [(1., (9, 18)), (1.5, (14, 28)), (2., (18, 36))] {
            let mut bar = Bar::default();
            bar.layout(600, cell, scale, None);
            let mut pixels = vec![BAR; bar.width * bar.height];
            bar.paint(&mut pixels, cell, 3..12);
            for (i, action) in BUTTONS.into_iter().enumerate() {
                let start = bar.start() + i * bar.button;
                assert_eq!(
                    bar.target(start + bar.button / 2, bar.height / 2, 480, false),
                    Target::Control(action)
                );
                let ink: Vec<_> = pixels
                    .chunks(bar.width)
                    .flat_map(|row| &row[start..start + bar.button])
                    .copied()
                    .collect();
                let green = ink
                    .iter()
                    .any(|c| ((c >> 8) & 255) > 120 && ((c >> 8) & 255) > (c >> 16));
                assert_eq!(green, action != Action::Close);
                assert_eq!(ink.contains(&0xff8881), action == Action::Close);
                assert_eq!(ink.contains(&0xad6c40), action != Action::Maximize);
                if action == Action::Minimize {
                    assert!(ink[..bar.button * (bar.height / 3)]
                        .iter()
                        .all(|c| *c == BAR));
                }
            }
            let old = pixels.clone();
            pixels.fill(BAR);
            bar.paint(&mut pixels, cell, 3..12);
            assert_eq!(old, pixels);
        }
    }

    #[test]
    fn like_target_does_not_move_window_controls() {
        for (width, scale, cell) in [
            (300, 1., (9, 18)),
            (600, 1.5, (14, 28)),
            (1280, 2., (18, 36)),
        ] {
            let mut bar = Bar::default();
            let before = bar.layout(width, cell, scale, None);
            let start = bar.start();
            let heart = Heart {
                index: 7,
                count: 0,
                highlight: false,
            };
            assert!(bar.layout(width, cell, scale, Some(heart)) > before);
            assert_eq!(bar.start(), start);
            let center = start - bar.button / 2;
            assert_eq!(
                bar.target(center, bar.height / 2, 480, false),
                Target::Control(Action::Like(7))
            );
            assert_eq!(
                bar.target(start + bar.button / 2, bar.height / 2, 480, false),
                Target::Control(Action::Minimize)
            );
            assert_eq!(
                bar.target(center - bar.button, bar.height / 2, 480, false),
                Target::Control(Action::Dislike(7))
            );
            let mut pixels = vec![BAR; bar.width * bar.height];
            bar.paint(&mut pixels, cell, 0..1);
            let middle = bar.width * (bar.height / 2) + center;
            assert_eq!(pixels[middle], BAR);
            bar.layout(width, cell, scale, Some(Heart { count: 1, ..heart }));
            bar.paint(&mut pixels, cell, 0..1);
            assert_eq!(pixels[middle], 0xff739b);
            bar.layout(width, cell, scale, None);
            assert_eq!(
                bar.target(center, bar.height / 2, 480, false),
                Target::Client
            );
        }
    }
}
