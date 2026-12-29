//! Transient help windows. No data from these views goes into an editor buffer.
mod messages;
use crate::app::Launcher;
use crate::notices::{Row, Target};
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
    messages: messages::Messages,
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
            messages: Default::default(),
            alipay: false,
            photo: None,
            switch: [Rect::default(); 2],
        }
    }
    pub(crate) fn messages(items: Vec<Row>, selected: Option<u64>, all_sessions: bool) -> Self {
        Self {
            messages: messages::Messages::new(items, selected, all_sessions),
            ..Self::new(Launcher::Messages)
        }
    }
    pub(crate) fn selected_notice(&self) -> Option<&Row> {
        self.messages.selected_row()
    }
    pub(crate) fn notice_feedback(&mut self, text: String) {
        self.messages.feedback = Some(text);
    }
    pub(crate) fn remove_notice(&mut self, target: Target) {
        self.messages.remove(target);
    }
    fn change(&mut self) {
        self.alipay = !self.alipay;
        self.photo = None;
    }
}

impl Pane for Info {
    fn kind(&self) -> PaneKind {
        PaneKind::Placeholder(self.launcher.label().into())
    }
    fn title(&self) -> String {
        if self.messages.all_sessions {
            return t!("Pending notifications");
        }
        robotou_core::i18n::tr(self.launcher.word()).into()
    }
    fn hints(&self) -> Vec<(String, String)> {
        if self.launcher != Launcher::Messages {
            return Vec::new();
        }
        vec![
            ("Enter".into(), "Open component".into()),
            ("Delete".into(), "Dismiss".into()),
            ("Ctrl+C".into(), "Copy".into()),
            ("F5".into(), "Refresh".into()),
            ("Esc".into(), "Back".into()),
        ]
    }
    fn handle_key(&mut self, k: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.launcher == Launcher::Messages {
            return self.messages.key(k, ctx);
        }
        if matches!(k.code, K::Tab | K::BackTab | K::Left | K::Right | K::Enter) {
            self.change();
            return Handled::Yes;
        }
        Handled::No
    }
    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if self.launcher == Launcher::Messages {
            return self.messages.mouse(ev, ctx);
        }
        match ev.kind {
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
            self.messages.render(area, buf);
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
