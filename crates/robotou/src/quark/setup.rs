//! Web access and optional local application registration.
use super::*;
use robotou_core::clipboard::{Clipboard, Copied};
use zeroize::{Zeroize, Zeroizing};

// The website owns its QR code. Its browser session never authorizes this client.
pub(super) const WEBSITE: &str = "https://pan.quark.cn/";

#[derive(Default)]
pub(super) struct Welcome {
    pub focus: usize,
    pub notice: Option<&'static str>,
    pub problem: Option<Error>,
}

pub(super) enum Action {
    LoginQr,
    RegisterQr,
    OpenWeb,
    CopyLink,
    Advanced,
    Close,
}

impl Welcome {
    pub fn rows(&self) -> Vec<String> {
        let mut rows = vec![
            tr("Sign in with a Quark QR code").into(),
            tr("Open Quark to scan a QR code").into(),
            tr("Advanced setup for robotou").into(),
            tr("Register a QR app").into(),
            format!("{WEBSITE}  Ctrl+C"),
            tr("Web sign-in only.").into(),
        ];
        if let Some(problem) = self.problem {
            rows.push(problem.text().into());
        } else {
            rows.push(tr("QR sign-in requires an approved Quark agent.").into());
        }
        rows
    }

    pub fn choose(&mut self, at: usize) {
        self.focus = at.min(3);
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        let key = robotou_core::suggest::form_key(key);
        match key.code {
            KeyCode::Esc => return Some(Action::Close),
            KeyCode::Down | KeyCode::Tab => self.focus = (self.focus + 1) % 4,
            KeyCode::Up | KeyCode::BackTab => self.focus = (self.focus + 3) % 4,
            KeyCode::Home => self.focus = 0,
            KeyCode::End => self.focus = 3,
            KeyCode::Enter if key.modifiers.is_empty() => {
                return Some(match self.focus {
                    0 => Action::LoginQr,
                    1 => Action::OpenWeb,
                    2 => Action::Advanced,
                    _ => Action::RegisterQr,
                })
            }
            _ if robotou_core::keymap::control(&key, 'l') => return Some(Action::LoginQr),
            _ if robotou_core::keymap::control(&key, 'c') => return Some(Action::CopyLink),
            _ => (),
        }
        None
    }

    pub fn copy(&mut self, clipboard: &mut Clipboard) {
        self.notice = Some(match clipboard.set(WEBSITE) {
            Copied::System => tr("Web link copied"),
            Copied::Terminal => tr("Link sent to terminal"),
            Copied::Internal => tr("Copied inside robotou only"),
        });
    }

    pub fn open(mut self, launch: impl FnOnce(&str) -> crate::web_local::LaunchMode) -> Self {
        self.notice = Some(match launch(WEBSITE) {
            crate::web_local::LaunchMode::Unavailable(_) => {
                self.focus = 1;
                tr("No browser. Copy the link.")
            }
            _ => tr("Continue in your browser"),
        });
        self
    }
}

#[derive(Default)]
pub(super) struct Setup {
    pub id: String,
    pub signing: Zeroizing<String>,
    pub secret: Zeroizing<String>,
    pub focus: usize,
    pub problem: Option<&'static str>,
    fixed_id: bool,
    pub qr: bool,
}

impl Setup {
    pub fn new(qr: bool) -> Self {
        let fixed_id = std::env::var_os("ROBOTOU_QUARK_CLIENT_ID").is_some();
        Self {
            id: drive::configured_id()
                .ok()
                .filter(|s| robotou_quark_addon::Client::valid_id(s))
                .unwrap_or_default(),
            focus: usize::from(fixed_id),
            fixed_id,
            qr,
            ..Self::default()
        }
    }

    pub fn rows(&self) -> Vec<String> {
        let masked = |v: &str| {
            if v.is_empty() {
                ""
            } else {
                "••••••"
            }
        };
        vec![
            format!("{}  {}", tr("Quark application ID"), self.id),
            format!("{}  {}", tr("Signing key"), masked(&self.signing)),
            if self.qr {
                format!("{}  {}", tr("Registered agent ID"), self.secret.as_str())
            } else {
                format!("{}  {}", tr("OAuth client secret"), masked(&self.secret))
            },
            format!("Ctrl+S  {}", tr("Save and sign in")),
            if self.qr {
                tr("Only use your own approved Quark agent.").into()
            } else {
                tr("Use a registered Quark app with this callback").into()
            },
            if self.qr {
                tr("The QR code appears after Quark accepts the application.").into()
            } else {
                robotou_quark_addon::REDIRECT.into()
            },
            tr("Keys are saved in the system keyring after authorization.").into(),
        ]
    }

    pub fn choose(&mut self, i: usize) {
        self.focus = i.clamp(usize::from(self.fixed_id), 3);
    }

    fn field(&mut self) -> Option<&mut String> {
        match self.focus {
            0 if !self.fixed_id => Some(&mut self.id),
            1 => Some(&mut self.signing),
            2 => Some(&mut self.secret),
            _ => None,
        }
    }

    pub fn insert(&mut self, text: &str) {
        if let Some(field) = self.field() {
            if field.len() + text.len() <= 4096
                && !text.chars().any(char::is_whitespace)
                && text.is_ascii()
                && !text.chars().any(char::is_control)
            {
                field.push_str(text);
                self.problem = None;
            } else {
                self.problem = Some(tr("Check the value and remove spaces or line breaks."));
            }
        }
    }

    // Returns true only for a deliberate submit of a complete form.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        let key = robotou_core::suggest::form_key(key);
        if robotou_core::suggest::save_key(&key)
            || (key.kind == KeyEventKind::Press
                && key.code == KeyCode::Enter
                && self.focus == 3
                && key.modifiers.is_empty())
        {
            self.focus = if !robotou_quark_addon::Client::valid_id(&self.id) {
                0
            } else if self.signing.is_empty() {
                1
            } else if self.secret.is_empty()
                || (self.qr && !robotou_quark_addon::Client::valid_id(&self.secret))
            {
                2
            } else {
                return true;
            };
            self.problem = Some(tr("Check the highlighted Quark application field."));
            return false;
        }
        let first = usize::from(self.fixed_id);
        match key.code {
            KeyCode::Tab | KeyCode::Down | KeyCode::Enter if key.kind == KeyEventKind::Press => {
                self.choose(if self.focus == 3 {
                    first
                } else {
                    self.focus + 1
                });
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.choose(if self.focus <= first {
                    3
                } else {
                    self.focus - 1
                });
            }
            KeyCode::Backspace => {
                if let Some(field) = self.field() {
                    field.pop();
                }
            }
            _ if robotou_core::keymap::control(&key, 'u') => {
                if let Some(field) = self.field() {
                    field.zeroize();
                }
            }
            KeyCode::Char(ch) if KeyModifiers::SHIFT.contains(key.modifiers) => {
                self.insert(ch.encode_utf8(&mut [0; 4]));
            }
            _ => (),
        }
        false
    }
}

/// The provider's browser link is transient. Never put it in a title, log or history.
pub(super) struct LoginLink {
    url: Zeroizing<String>,
    notice: &'static str,
}

impl LoginLink {
    pub fn new(url: &str, launched: bool) -> Self {
        Self {
            url: Zeroizing::new(url.to_owned()),
            notice: if launched {
                tr("Complete Quark sign-in in your browser")
            } else {
                tr("No browser. Copy the link.")
            },
        }
    }

    pub fn rows(&self) -> Vec<String> {
        vec![
            self.notice.into(),
            tr("Ctrl+C  Copy Quark authorization link").into(),
            tr("Open it on this computer within 3 minutes.").into(),
            tr("If Quark shows a QR code, scan it with the Quark app.").into(),
        ]
    }

    pub fn copy(&mut self, clipboard: &mut Clipboard) {
        self.notice = match clipboard.set(&self.url) {
            Copied::System => tr("Authorization link copied"),
            Copied::Terminal => tr("Link sent to terminal"),
            Copied::Internal => tr("Copied inside robotou only"),
        };
    }
}
