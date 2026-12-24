//! Only a live provider-issued authorization page is scannable. Browser OAuth
//! links and the public website never enter this renderer.
use super::*;
use qrcode::{render::unicode::Dense1x2, EcLevel, QrCode};
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::{Clear, Paragraph},
    Frame,
};
use robotou_core::clipboard::{Clipboard, Copied};
use robotou_quark_addon::QrApp;
use zeroize::Zeroizing;

pub(super) struct Login {
    pub app: Option<Arc<QrApp>>,
    pub page: Option<Page>,
    pub error: Option<Error>,
}

pub(super) struct Page {
    url: Zeroizing<String>,
    code: Option<Zeroizing<String>>,
    expires: Instant,
    size: (u16, u16),
    notice: Option<&'static str>,
}

impl Page {
    pub fn new(url: &str, expires: Instant) -> Self {
        let code = QrCode::with_error_correction_level(url, EcLevel::L)
            .ok()
            .map(|q| Zeroizing::new(q.render::<Dense1x2>().quiet_zone(true).build()));
        let size = code.as_ref().map_or((0, 0), |s| {
            let width = s.lines().next().map_or(0, |l| l.chars().count()) as u16;
            (width + 2, s.lines().count() as u16 + 3)
        });
        Self {
            url: Zeroizing::new(url.into()),
            code,
            expires,
            size,
            notice: None,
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
    pub(crate) fn draw_login_qr(&self, frame: &mut Frame, screen: Rect) -> bool {
        let Some(page) = self.qr.as_ref().and_then(|qr| qr.page.as_ref()) else {
            return false;
        };
        let Some(area) = page.area(screen) else {
            return false;
        };
        let title = page
            .notice
            .unwrap_or_else(|| tr("Quark · scan to authorize"));
        let panel = robotou_core::theme::window_block().title(format!(" {title} "));
        let inner = panel.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(panel, area);
        let style = Style::reset()
            .fg(Color::Rgb(0, 0, 0))
            .bg(Color::Rgb(255, 255, 255));
        let code_area = Rect::new(inner.x, inner.y, inner.width, inner.height - 1);
        frame.render_widget(
            Paragraph::new(page.code.as_ref().unwrap().as_str()).style(style),
            code_area,
        );
        frame.render_widget(
            Paragraph::new(tr("R New · Ctrl+C Link · Esc Exit")).centered(),
            Rect::new(inner.x, code_area.bottom(), inner.width, 1),
        );
        true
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
