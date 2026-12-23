//! The menu row and the native window share a single physical pointer map.
use super::paint::{Canvas, BAR};
use std::{
    ops::Range,
    time::{Duration, Instant},
};
use winit::{
    dpi::PhysicalPosition,
    event::{ElementState, MouseButton},
    window::{CursorIcon, ResizeDirection, Window},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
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
    pub fn layout(&mut self, width: usize, cell: (u16, u16), scale: f64) -> u16 {
        self.width = width;
        self.button = ((36. * scale).round() as usize).min(width / 6);
        self.edge = (4. * scale).round() as usize;
        self.height = ((32. * scale).round() as usize).max(cell.1 as usize);
        self.padding = self.height - cell.1 as usize;
        (self.button * 3 + self.edge).div_ceil(cell.0 as usize) as u16
    }

    fn start(&self) -> usize {
        self.width.saturating_sub(self.button * 3)
    }

    pub fn paint(
        &mut self,
        pixels: &mut [u32],
        cell: (u16, u16),
        drag: Range<u16>,
        maximized: bool,
    ) {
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
            draw_control(&mut buf, &self.logo, left, top, action, maximized);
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

// Reuse the same crown on both buttons. The soil rim hides the base of the leaves.
fn draw_control(
    buf: &mut Canvas<'_>,
    logo: &image::RgbaImage,
    x: usize,
    y: usize,
    action: Action,
    maximized: bool,
) {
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
            // A small pair of overlapping frames identifies the restore action.
            if maximized {
                let w = (size / 4).max(3);
                for d in [0, w / 3] {
                    let left = x + size - w - d;
                    let top = y + d;
                    buf.rect(left, top, w, w, 0xc8e3fa);
                    buf.rect(left + 1, top + 1, w - 2, w - 2, BAR);
                }
            }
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
            bar.layout(600, cell, scale);
            let mut pixels = vec![BAR; bar.width * bar.height];
            bar.paint(&mut pixels, cell, 3..12, false);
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
            bar.paint(&mut pixels, cell, 3..12, true);
            assert_ne!(old, pixels);
        }
    }
}
