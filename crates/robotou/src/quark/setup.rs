//! Local application registration. Secrets never enter the picker query or history.
use super::*;
use zeroize::{Zeroize, Zeroizing};

#[derive(Default)]
pub(super) struct Setup {
    pub id: String,
    pub signing: Zeroizing<String>,
    pub secret: Zeroizing<String>,
    pub focus: usize,
    pub problem: Option<&'static str>,
    fixed_id: bool,
}

impl Setup {
    pub fn new() -> Self {
        let fixed_id = std::env::var_os("ROBOTOU_QUARK_CLIENT_ID").is_some();
        Self {
            id: drive::configured_id()
                .ok()
                .filter(|s| robotou_quark_addon::Client::valid_id(s))
                .unwrap_or_default(),
            focus: usize::from(fixed_id),
            fixed_id,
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
            format!("{}  {}", tr("OAuth client secret"), masked(&self.secret)),
            format!("Ctrl+S  {}", tr("Save and sign in")),
            tr("Use a registered Quark app with this callback").into(),
            robotou_quark_addon::REDIRECT.into(),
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
            } else if self.secret.is_empty() {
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
