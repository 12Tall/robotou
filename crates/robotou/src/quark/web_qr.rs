//! Render the current scan code without retaining a copyable login URL.
use super::*;
use qrcode::{render::unicode::Dense1x2, EcLevel, QrCode};
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::{Clear, Paragraph},
    Frame,
};
use zeroize::Zeroizing;

pub(super) struct Login {
    pub page: Option<Page>,
    pub error: Option<Error>,
}

pub(super) struct Page {
    code: Option<Zeroizing<String>>,
    expires: Instant,
    size: (u16, u16),
}

impl Page {
    pub fn new(url: &str, expires: Instant) -> Self {
        let code = QrCode::with_error_correction_level(url, EcLevel::L)
            .ok()
            .map(|q| Zeroizing::new(q.render::<Dense1x2>().quiet_zone(true).build()));
        let size = code.as_ref().map_or((0, 0), |s| {
            let width = s.lines().next().map_or(0, |l| l.chars().count()) as u16;
            (width + 2, s.lines().count() as u16 + 2)
        });
        Self {
            code,
            expires,
            size,
        }
    }
    pub fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }
    fn fallback(&self) -> Vec<String> {
        if self.code.is_none() || self.expired() {
            return vec![Error::QrExpired.text().into()];
        }
        let (w, h) = self.size;
        vec![format!("{} {w}×{h}", tr("Resize for QR code"))]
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
    pub(crate) fn draw_login_qr(&self, frame: &mut Frame, screen: Rect) -> bool {
        let Some(page) = self.qr.as_ref().and_then(|qr| qr.page.as_ref()) else {
            return false;
        };
        let Some(area) = page.area(screen) else {
            return false;
        };
        let title = tr("Scan with the Quark app");
        let panel = robotou_core::theme::window_block().title(format!(" {title} "));
        let inner = panel.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(panel, area);
        let style = Style::reset()
            .fg(Color::Rgb(0, 0, 0))
            .bg(Color::Rgb(255, 255, 255));
        frame.render_widget(
            Paragraph::new(page.code.as_ref().unwrap().as_str()).style(style),
            inner,
        );
        true
    }

    pub(crate) fn qr_active(&self) -> bool {
        self.qr.is_some()
    }

    pub(super) fn start_qr(&mut self, path: Option<String>) {
        self.worker = None;
        self.qr = Some(Login {
            page: None,
            error: None,
        });
        self.start(Task::Qr(path));
        if let Some(err) = self.error.take() {
            self.qr.as_mut().unwrap().error = Some(err);
        }
    }

    pub(super) fn qr_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Press && key.code == KeyCode::Esc {
            self.worker = None;
            self.qr = None;
            return true;
        }
        false
    }
}

impl Login {
    pub fn rows(&self) -> Vec<String> {
        if let Some(e) = self.error {
            let message = match e {
                Error::WebRequest | Error::Protocol | Error::WebLogin => {
                    tr("Could not sign in. Reopen Quark Drive to try again.")
                }
                _ => e.text(),
            };
            return vec![message.into()];
        }
        if let Some(page) = &self.page {
            return page.fallback();
        }
        vec![tr("Requesting Quark login code…").into()]
    }
}
