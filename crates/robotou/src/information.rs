//! Transient help windows. No data from these views goes into an editor buffer.
use crate::app::Launcher;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode as K, KeyEvent, MouseButton, MouseEvent, MouseEventKind as Mouse},
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Paragraph, Widget, Wrap},
};
use robotou_core::{
    graphics::{self, Raster},
    t, Ctx, Handled, Pane, PaneKind, ScrollbarRegion,
};
use std::sync::Arc;

pub struct Info {
    launcher: Launcher,
    text: String,
    offset: u16,
    max: u16,
    alipay: bool,
    photo: Option<Photo>,
    switch: [Rect; 2],
}

pub struct Photo {
    size: (u32, u32),
    rgb: image::RgbImage,
    pixels: Arc<Vec<u8>>,
}

impl Photo {
    pub fn new(rgb: image::RgbImage) -> Self {
        Self {
            size: (0, 0),
            rgb,
            pixels: Arc::default(),
        }
    }
    pub fn draw(&mut self, area: Rect) {
        let Some((cw, ch)) = graphics::cell_size() else {
            return;
        };
        if area.is_empty() {
            return;
        }
        let w = u32::from(area.width) * u32::from(cw);
        let h = u32::from(area.height) * u32::from(ch);
        let scale = (w as f64 / self.rgb.width() as f64).min(h as f64 / self.rgb.height() as f64);
        let size = (
            (self.rgb.width() as f64 * scale).round() as u32,
            (self.rgb.height() as f64 * scale).round() as u32,
        );
        if self.size != size {
            self.pixels = Arc::new(
                image::imageops::resize(
                    &self.rgb,
                    size.0,
                    size.1,
                    image::imageops::FilterType::Triangle,
                )
                .into_raw(),
            );
            self.size = size;
        }
        graphics::raster(
            area,
            size.0,
            size.1,
            Raster::ModalPhoto(self.pixels.clone()),
        );
    }
}

impl Info {
    pub fn new(launcher: Launcher) -> Self {
        Self {
            launcher,
            text: String::new(),
            offset: 0,
            max: 0,
            alipay: false,
            photo: None,
            switch: [Rect::default(); 2],
        }
    }
    pub fn messages(text: String) -> Self {
        Self {
            text,
            ..Self::new(Launcher::Messages)
        }
    }
    fn change(&mut self) {
        self.alipay = !self.alipay;
        self.photo = None;
    }
    fn key(&mut self, key: K) -> Handled {
        if self.launcher == Launcher::Support {
            if matches!(key, K::Tab | K::BackTab | K::Left | K::Right | K::Enter) {
                self.change();
                return Handled::Yes;
            }
            return Handled::No;
        }
        self.offset = match key {
            K::Up => self.offset.saturating_sub(1),
            K::Down => self.offset.saturating_add(1),
            K::PageUp => self.offset.saturating_sub(10),
            K::PageDown => self.offset.saturating_add(10),
            K::Home => 0,
            K::End => self.max,
            _ => return Handled::No,
        }
        .min(self.max);
        Handled::Yes
    }
}

impl Pane for Info {
    fn kind(&self) -> PaneKind {
        PaneKind::Placeholder(self.launcher.label().into())
    }
    fn title(&self) -> String {
        robotou_core::i18n::tr(self.launcher.word()).into()
    }
    fn handle_key(&mut self, k: KeyEvent, _: &mut Ctx) -> Handled {
        self.key(k.code)
    }
    fn handle_mouse(&mut self, ev: MouseEvent, _: &mut Ctx) -> Handled {
        match ev.kind {
            Mouse::ScrollUp => self.key(K::Up),
            Mouse::ScrollDown => self.key(K::Down),
            Mouse::Down(MouseButton::Left) => {
                let Some(index) = self
                    .switch
                    .iter()
                    .position(|r| r.contains((ev.column, ev.row).into()))
                else {
                    return Handled::No;
                };
                if self.alipay != (index == 1) {
                    self.change();
                }
                Handled::Yes
            }
            _ => Handled::No,
        }
    }
    fn render(&mut self, area: Rect, buf: &mut Buffer, _: bool, _: &mut Vec<ScrollbarRegion>) {
        if area.is_empty() {
            return;
        }
        if self.launcher == Launcher::Messages {
            let list = Paragraph::new(self.text.as_str()).wrap(Wrap { trim: false });
            self.max = list
                .line_count(area.width)
                .saturating_sub(area.height as usize)
                .min(u16::MAX as usize) as u16;
            self.offset = self.offset.min(self.max);
            list.scroll((self.offset, 0)).render(area, buf);
            return;
        }
        let paypal = "PayPal";
        let ali = t!("Alipay");
        let tab = |label: &str, selected| {
            if selected {
                format!("[ {label} ]")
            } else {
                format!("  {label}  ")
            }
        };
        let left = tab(paypal, !self.alipay);
        let right = tab(&ali, self.alipay);
        let start = robotou_core::cells::width(&left) as u16 + 1;
        let line = Rect::new(0, 0, area.width, 1);
        self.switch = [
            Rect::new(0, 0, start - 1, 1).intersection(line),
            Rect::new(start, 0, robotou_core::cells::width(&right) as u16, 1).intersection(line),
        ];
        let tabs = format!("{left} {right}");
        buf.set_stringn(
            area.x,
            area.y,
            format!("{tabs}   ← → / Tab"),
            area.width as usize,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
        if area.height < 3 {
            return;
        }
        buf.set_stringn(
            area.x,
            area.y + 1,
            t!("Optional tips support development. Thank you!"),
            area.width as usize,
            Style::default(),
        );
        let body = Rect::new(area.x, area.y + 2, area.width, area.height - 2);
        if graphics::cell_size().is_none() {
            let file = if self.alipay {
                "support_alipay.jpg"
            } else {
                "support_paypal.png"
            };
            Paragraph::new(format!(
                "https://github.com/12Tall/robotou/blob/v{}/assets/support/{file}",
                env!("CARGO_PKG_VERSION")
            ))
            .wrap(Wrap { trim: false })
            .render(body, buf);
            return;
        }
        let photo = self.photo.get_or_insert_with(|| {
            let bytes: &[u8] = if self.alipay {
                include_bytes!("../../../assets/support/support_alipay.jpg")
            } else {
                include_bytes!("../../../assets/support/support_paypal.png")
            };
            let mut img = image::load_from_memory(bytes)
                .expect("bundled support image")
                .into_rgba8();
            for p in img.pixels_mut() {
                let a = u16::from(p[3]);
                for c in &mut p.0[..3] {
                    *c = (255 - (255 - u16::from(*c)) * a / 255) as u8;
                }
            }
            Photo::new(image::DynamicImage::ImageRgba8(img).into_rgb8())
        });
        photo.draw(body);
    }
}
