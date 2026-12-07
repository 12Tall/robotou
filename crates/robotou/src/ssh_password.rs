//! Asking for a host's password when it does not take a key: the popup, and connecting again with
//! what was typed. `ssh` gets it through [`robotou_remote::askpass`].

use std::sync::{Arc, OnceLock};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::clipboard::Clipboard;
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_remote::{Askpass, ConnectionState, SshError, Wanted};
use zeroize::Zeroizing;

use crate::app::App;
use crate::modes::Mode;

/// The passwords typed since robotou started, kept when the workspace changes. None in tests.
pub(crate) fn shared() -> Option<Arc<Askpass>> {
    static SHARED: OnceLock<Option<Arc<Askpass>>> = OnceLock::new();
    if cfg!(test) {
        return None;
    }
    SHARED
        .get_or_init(|| Some(Arc::new(Askpass::new(std::env::current_exe().ok()?))))
        .clone()
}

/// The popup that asks for a password.
pub struct PasswordState {
    destination: String,
    wanted: Wanted,
    text: Zeroizing<String>,
}

impl std::fmt::Debug for PasswordState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordState")
            .field("destination", &self.destination)
            .field("wanted", &self.wanted)
            .finish_non_exhaustive()
    }
}

impl PasswordState {
    pub fn new(destination: &str, wanted: Wanted) -> PasswordState {
        PasswordState {
            destination: destination.into(),
            wanted,
            // Room enough that typing does not leave copies behind as it grows.
            text: Zeroizing::new(String::with_capacity(256)),
        }
    }

    /// What was typed, as the popup shows it.
    pub fn shown(&self) -> String {
        "•".repeat(self.text.chars().count())
    }

    /// What the popup says below the input.
    pub fn rows(&self) -> Vec<String> {
        let who = &self.wanted.who;
        let mut rows = vec![String::new()];
        if self.wanted.wrong {
            rows.push(t!("{who} refused that password; try again", who));
        } else {
            rows.push(t!("{who} did not take a key: type its password", who));
        }
        rows.push(tr("Kept in memory until ssh disconnect or quitting").into());
        rows
    }

    /// Adds pasted text, up to its first line end.
    pub fn paste(&mut self, text: &str) {
        self.text.push_str(text.lines().next().unwrap_or_default());
    }
}

impl App {
    /// Opens the popup when the connection stopped for want of a password, once nothing else has
    /// the keyboard. True when it opened.
    pub(crate) fn ask_for_password(&mut self) -> bool {
        let (Some(conn), Some(askpass), Mode::Normal) =
            (&self.remote.connection, &self.remote.askpass, &self.mode)
        else {
            return false;
        };
        if !matches!(
            conn.state(),
            ConnectionState::AuthRequired(SshError::AuthRequired(_))
        ) {
            return false;
        }
        let Some(wanted) = askpass.take_wanted(conn.destination()) else {
            return false;
        };
        self.mode = Mode::Password(PasswordState::new(conn.destination(), wanted));
        true
    }

    /// Keys of the password popup: Enter connects with it, Esc gives up.
    pub(crate) fn handle_password_key(&mut self, key: KeyEvent) {
        let Mode::Password(state) = &mut self.mode else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.cancel_password();
            }
            KeyCode::Enter if !state.text.is_empty() => self.use_password(),
            KeyCode::Backspace => {
                state.text.pop();
            }
            KeyCode::Char('u') if ctrl => state.text.clear(),
            KeyCode::Char('v' | 'V') if ctrl => {
                if let Some(text) = Clipboard::new().get() {
                    state.paste(&text);
                }
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                state.text.push(c)
            }
            _ => {}
        }
    }

    /// Connects again with the password typed; a folder that was to open still does.
    fn use_password(&mut self) {
        let Mode::Password(state) = std::mem::take(&mut self.mode) else {
            return;
        };
        let (Some(conn), Some(askpass)) = (&mut self.remote.connection, &self.remote.askpass)
        else {
            return;
        };
        // Another host was connected to meanwhile (by a plugin, say).
        if conn.destination() != state.destination {
            return;
        }
        askpass.set(&state.destination, &state.wanted.who, state.text);
        conn.connect();
    }

    /// No password: the status line goes on saying that the login needs one, and nothing opens
    /// by itself later.
    pub(crate) fn cancel_password(&mut self) {
        self.remote.pending_open = None;
    }
}
