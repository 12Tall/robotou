//! Only a live provider-issued authorization page is scannable. Browser OAuth
//! links and the public website never enter this renderer.
use super::*;
use crate::preview::inline::{
    graphics::{self, Display, Paint, Placement, Protocol},
    next_image_id,
};
use qrcode::{render::unicode::Dense1x2, EcLevel, QrCode};
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::{Block, Clear, Paragraph},
    Frame,
};
use robotou_core::clipboard::{Clipboard, Copied};
use robotou_quark_addon::QrApp;
use std::cell::RefCell;
use zeroize::Zeroizing;

pub(super) struct Login {
    pub app: Option<Arc<QrApp>>,
    pub page: Option<Page>,
    pub error: Option<Error>,
}

pub(super) struct Page {
    url: Zeroizing<String>,
    // Keep only the live code and its most recent rendering in memory.
    matrix: Option<Zeroizing<Vec<u8>>>,
    painted: RefCell<Option<Paint>>,
    code: Option<Zeroizing<String>>,
    expires: Instant,
    size: (u16, u16),
    notice: Option<&'static str>,
}

impl Page {
    pub fn new(url: &str, expires: Instant) -> Self {
        let qr = QrCode::with_error_correction_level(url, EcLevel::L).ok();
        let code = qr
            .as_ref()
            .map(|q| Zeroizing::new(q.render::<Dense1x2>().quiet_zone(true).build()));
        let matrix = qr.map(|q| {
            Zeroizing::new(
                q.into_colors()
                    .into_iter()
                    .map(|color| if color == qrcode::Color::Dark { 0 } else { 255 })
                    .collect(),
            )
        });
        let size = code.as_ref().map_or((0, 0), |s| {
            let width = s.lines().next().map_or(0, |l| l.chars().count()) as u16;
            (width + 2, s.lines().count() as u16 + 3)
        });
        Self {
            url: Zeroizing::new(url.into()),
            matrix,
            painted: RefCell::default(),
            code,
            expires,
            size,
            notice: None,
        }
    }
    fn paint(&self, screen: Rect, display: Display) -> Option<Paint> {
        if self.expired()
            || display.protocol == Protocol::Text
            || screen.width < 8
            || screen.height < 5
        {
            return None;
        }
        let matrix = self.matrix.as_ref()?;
        let modules = (matrix.len() as u32).isqrt();
        let (cw, ch) = (u32::from(display.cell.0), u32::from(display.cell.1));
        // Integer modules and a four-module quiet zone survive terminal cell rounding.
        let available = (u32::from(screen.width - 2) * cw)
            .min(u32::from(screen.height - 3) * ch)
            .min(576);
        let scale = available / (modules + 8);
        if scale < 2 {
            return None;
        }
        let side = (modules + 8) * scale;
        let (cols, rows) = (side.div_ceil(cw) as u16, side.div_ceil(ch) as u16);
        let mut cached = self.painted.borrow_mut();
        if !cached
            .as_ref()
            .is_some_and(|p| p.placement.width == side && p.placement.protocol == display.protocol)
        {
            let rgb = image::RgbImage::from_fn(side, side, |x, y| {
                let (x, y) = (x / scale, y / scale);
                let value = if (4..modules + 4).contains(&x) && (4..modules + 4).contains(&y) {
                    matrix[((y - 4) * modules + x - 4) as usize]
                } else {
                    255
                };
                image::Rgb([value; 3])
            });
            let data = graphics::encode(display.protocol, &rgb).ok()?;
            *cached = Some(Paint {
                placement: Placement {
                    id: next_image_id(),
                    protocol: display.protocol,
                    x: 0,
                    y: 0,
                    cols,
                    rows,
                    width: side,
                    height: side,
                },
                data,
            });
        }
        let mut paint = cached.clone()?;
        let p = &mut paint.placement;
        p.cols = cols;
        p.rows = rows;
        p.x = screen.x + (screen.width - cols) / 2;
        p.y = screen.y + (screen.height - rows - 1) / 2;
        Some(paint)
    }

    fn panel(&self, screen: Rect, display: Display) -> Option<(Rect, bool)> {
        if let Some(paint) = self.paint(screen, display) {
            let p = paint.placement;
            let width = (p.cols + 2).max(34).min(screen.width);
            Some((
                Rect::new(
                    screen.x + (screen.width - width) / 2,
                    p.y - 1,
                    width,
                    p.rows + 3,
                ),
                true,
            ))
        } else {
            self.area(screen).map(|area| (area, false))
        }
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }
    pub fn copy(&mut self, clipboard: &mut Clipboard) {
        if self.expired() {
            return;
        }
        self.notice = Some(match clipboard.set(&self.url) {
            Copied::System => tr("Authorization link copied"),
            Copied::Terminal => tr("Link sent to terminal"),
            Copied::Internal => tr("Copied inside robotou only"),
        });
    }
    fn fallback(&self) -> Vec<String> {
        if self.expired() {
            return vec![Error::QrExpired.text().into()];
        }
        let (w, h) = self.size;
        let mut rows = vec![self
            .notice
            .unwrap_or_else(|| tr("Waiting for Quark approval…"))
            .into()];
        if self.code.is_some() {
            rows.push(format!("{} {w}×{h}", tr("Resize for QR code")));
        }
        rows.push(tr("Ctrl+C  Copy Quark authorization link").into());
        rows.push(tr("R  New code   Esc  Cancel").into());
        rows
    }
    pub(super) fn area(&self, screen: Rect) -> Option<Rect> {
        let (w, h) = self.size;
        if self.code.is_none() || self.expired() || screen.width < w || screen.height < h {
            return None;
        }
        Some(Rect::new(
            screen.x + (screen.width - w) / 2,
            screen.y + (screen.height - h) / 2,
            w,
            h,
        ))
    }
}

impl Picker {
    pub(crate) fn login_paint(&self, screen: Rect, display: Display) -> Option<Paint> {
        self.qr.as_ref()?.page.as_ref()?.paint(screen, display)
    }

    pub(crate) fn draw_login_qr(&self, frame: &mut Frame, screen: Rect, display: Display) -> bool {
        let Some(page) = self.qr.as_ref().and_then(|qr| qr.page.as_ref()) else {
            return false;
        };
        let Some((area, pixels)) = page.panel(screen, display) else {
            return false;
        };
        let title = page
            .notice
            .unwrap_or_else(|| tr("Quark · scan to authorize"));
        let panel = Block::bordered().title(format!(" {title} "));
        let inner = panel.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(panel, area);
        let style = Style::reset()
            .fg(Color::Rgb(0, 0, 0))
            .bg(Color::Rgb(255, 255, 255));
        let code_area = Rect::new(inner.x, inner.y, inner.width, inner.height - 1);
        if !pixels {
            frame.render_widget(
                Paragraph::new(page.code.as_ref().unwrap().as_str()).style(style),
                code_area,
            );
        }
        frame.render_widget(
            Paragraph::new(tr("R New · Ctrl+C Link · Esc Exit")).centered(),
            Rect::new(inner.x, code_area.bottom(), inner.width, 1),
        );
        true
    }

    pub(crate) fn qr_click(
        &self,
        screen: Rect,
        display: Display,
        x: u16,
        y: u16,
    ) -> Option<KeyEvent> {
        let (panel, _) = self.qr.as_ref()?.page.as_ref()?.panel(screen, display)?;
        if y != panel.bottom() - 2 {
            return None;
        }
        let text = tr("R New · Ctrl+C Link · Esc Exit");
        let width = unicode_width::UnicodeWidthStr::width(text) as u16;
        if width > panel.width - 2 {
            return None;
        }
        let mut start = panel.x + (panel.width - width) / 2;
        for (part, action) in text.split(" · ").zip([
            KeyCode::Char('r').into(),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyCode::Esc.into(),
        ]) {
            let end = start + unicode_width::UnicodeWidthStr::width(part) as u16;
            if (start..end).contains(&x) {
                return Some(action);
            }
            start = end + 3;
        }
        None
    }

    pub(crate) fn qr_active(&self) -> bool {
        self.qr.is_some()
    }

    pub(super) fn start_qr(&mut self, app: Option<Arc<QrApp>>) {
        self.worker = None;
        self.link = None;
        self.welcome = None;
        self.qr = Some(Login {
            app: app.clone(),
            page: None,
            error: None,
        });
        self.start(Task::Qr(app));
        if let Some(err) = self.error.take() {
            self.qr.as_mut().unwrap().error = Some(err);
        }
    }

    pub(super) fn wants_qr_refresh(&self, key: KeyEvent) -> bool {
        let Some(qr) = &self.qr else { return false };
        key.kind == KeyEventKind::Press
            && matches!(key.code, KeyCode::Char('r' | 'R'))
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && (qr.page.is_some() || qr.error.is_some())
    }

    pub(super) fn qr_key(&mut self, key: KeyEvent) -> bool {
        if key.kind != KeyEventKind::Press {
            return false;
        }
        let refresh = self.wants_qr_refresh(key);
        let qr = self.qr.as_mut().unwrap();
        if key.code == KeyCode::Esc {
            self.worker = None;
            self.qr = None;
            self.welcome = Some(setup::Welcome {
                focus: if drive::uses_qr() { 2 } else { 1 },
                problem: drive::configured_id().err(),
                ..Default::default()
            });
        } else if refresh {
            let app = qr.app.clone();
            self.start_qr(app);
        } else if robotou_core::keymap::control(&key, 'c') {
            if let Some(page) = qr.page.as_mut() {
                page.copy(&mut Clipboard::new())
            }
        }
        false
    }
}

impl Login {
    pub fn rows(&self) -> Vec<String> {
        if let Some(e) = self.error {
            let message = match e {
                Error::Denied => tr("Quark did not approve this login."),
                Error::Command | Error::Protocol | Error::SignIn => {
                    tr("QR sign-in failed. Check app access and connectivity.")
                }
                _ => e.text(),
            };
            return vec![message.into(), tr("R  New code   Esc  Cancel").into()];
        }
        if let Some(page) = &self.page {
            return page.fallback();
        }
        vec![tr("Requesting Quark login code…").into()]
    }
}
