//! What a login needs of the user: a host's password when it does not take a key, a key's passphrase,
//! a one-time code, and trust in the key of a host not seen before. The popups, and connecting again with the answer. `ssh` gets it through [`robotou_remote::askpass`].

use std::sync::{Arc, OnceLock};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::clipboard::Clipboard;
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_remote::{Askpass, CodeAsked, ConnectionState, NewKey, SshError, Wanted};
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

/// What the popup asks for.
#[derive(Debug)]
enum Secret {
    /// A password or passphrase: robotou connects again with it.
    Kept(Wanted),
    /// A code, for the run of `ssh` that waits for it.
    Once(CodeAsked),
}

/// The popup that asks for a password, a passphrase or a code.
pub struct PasswordState {
    destination: String,
    secret: Secret,
    text: Zeroizing<String>,
}

impl std::fmt::Debug for PasswordState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordState")
            .field("destination", &self.destination)
            .field("secret", &self.secret)
            .finish_non_exhaustive()
    }
}

impl PasswordState {
    pub fn new(destination: &str, wanted: Wanted) -> PasswordState {
        PasswordState::asking(destination, Secret::Kept(wanted))
    }

    /// The popup for a code.
    pub fn code(destination: &str, asked: CodeAsked) -> PasswordState {
        PasswordState::asking(destination, Secret::Once(asked))
    }

    fn asking(destination: &str, secret: Secret) -> PasswordState {
        PasswordState {
            destination: destination.into(),
            secret,
            // Room enough that typing does not leave copies behind as it grows.
            text: Zeroizing::new(String::with_capacity(256)),
        }
    }

    pub fn title(&self) -> &'static str {
        match &self.secret {
            Secret::Kept(wanted) if wanted.passphrase => " SSH key passphrase ",
            Secret::Kept(_) => " SSH password ",
            Secret::Once(_) => " SSH code ",
        }
    }

    /// Whether Enter on nothing means something: to go on without the key.
    fn may_be_empty(&self) -> bool {
        matches!(&self.secret, Secret::Kept(wanted) if wanted.passphrase)
    }

    /// What was typed, as the popup shows it.
    pub fn shown(&self) -> String {
        "•".repeat(self.text.chars().count())
    }

    /// What the popup says below the input.
    pub fn rows(&self) -> Vec<String> {
        let mut rows = vec![String::new()];
        let wanted = match &self.secret {
            Secret::Kept(wanted) => wanted,
            Secret::Once(CodeAsked { who, prompt, .. }) => {
                rows.push(t!("{who} asks:", who));
                rows.push(format!("  {prompt}"));
                rows.push(String::new());
                rows.push(
                    tr("Used once and not kept; each connection may ask for a new one").into(),
                );
                return rows;
            }
        };
        let who = &wanted.who;
        if wanted.passphrase {
            rows.push(if wanted.wrong {
                tr("That passphrase did not open the key; try again").into()
            } else {
                tr("The key has a passphrase:").into()
            });
            rows.push(format!("  {who}"));
            rows.push(tr("Enter on nothing goes on without this key").into());
        } else if wanted.wrong && wanted.with_code {
            rows.push(t!(
                "{who} refused the password or the code; type the password again",
                who
            ));
        } else if wanted.wrong {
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

/// The popup that asks whether to trust a new host's key. `yes` is typed in full, so that a key
/// pressed for something else never trusts a host.
#[derive(Debug)]
pub struct HostKeyState {
    destination: String,
    key: NewKey,
    pub text: String,
    /// Enter was pressed on something else than `yes`.
    unclear: bool,
}

impl HostKeyState {
    pub fn new(destination: &str, key: NewKey) -> HostKeyState {
        HostKeyState {
            destination: destination.into(),
            key,
            text: String::new(),
            unclear: false,
        }
    }

    /// What the popup says below the input.
    pub fn rows(&self) -> Vec<String> {
        let NewKey {
            host,
            kind,
            fingerprint,
        } = &self.key;
        let mut rows = vec![
            String::new(),
            t!("First connection to {host}", host),
            t!("Its {kind} key:", kind),
            format!("  {fingerprint}"),
            String::new(),
            tr("Compare it with the host's own, then type yes to trust it").into(),
            tr("ssh adds it to known_hosts").into(),
        ];
        if self.unclear {
            rows.push(String::new());
            rows.push(tr("Not trusted: type yes, or Esc to give up").into());
        }
        rows
    }
}

impl App {
    /// Opens a popup when the connection stopped for want of a password, a passphrase or trust in the
    /// host's key, or waits for a code, once nothing else has the keyboard. Closes the one for a code
    /// nobody waits for any more. True when something changed.
    pub(crate) fn ask_for_login(&mut self) -> bool {
        if let Mode::Password(PasswordState {
            secret: Secret::Once(asked),
            ..
        }) = &self.mode
        {
            let waiting = self
                .remote
                .askpass
                .as_ref()
                .is_some_and(|askpass| askpass.is_waiting(asked));
            if !waiting {
                self.mode = Mode::Normal;
            }
            return !waiting;
        }
        let (Some(conn), Some(askpass), Mode::Normal) =
            (&self.remote.connection, &self.remote.askpass, &self.mode)
        else {
            return false;
        };
        let destination = conn.destination();
        if !conn.may_ask_user() {
            return false;
        }
        if let Some(asked) = askpass.code_asked(destination) {
            self.mode = Mode::Password(PasswordState::code(destination, asked));
            return true;
        }
        let popup = match conn.state() {
            ConnectionState::AuthRequired(SshError::AuthRequired(_)) => askpass
                .take_wanted(destination)
                .map(|wanted| Mode::Password(PasswordState::new(destination, wanted))),
            ConnectionState::AuthRequired(SshError::HostKeyUnknown(_)) => askpass
                .take_new_key(destination)
                .map(|key| Mode::HostKey(HostKeyState::new(destination, key))),
            _ => None,
        };
        let Some(popup) = popup else {
            return false;
        };
        self.mode = popup;
        true
    }

    /// Keys of the host key popup: `yes` and Enter trusts it and connects, Esc gives up.
    pub(crate) fn handle_host_key_key(&mut self, key: KeyEvent) {
        let Mode::HostKey(state) = &mut self.mode else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.cancel_login();
            }
            KeyCode::Enter if state.text.trim().eq_ignore_ascii_case("yes") => {
                self.trust_host_key()
            }
            KeyCode::Enter => {
                state.unclear = true;
                state.text.clear();
            }
            KeyCode::Tab if "yes".starts_with(&state.text.to_ascii_lowercase()) => {
                state.text = "yes".into();
            }
            KeyCode::Backspace => {
                state.text.pop();
            }
            KeyCode::Char('u') if ctrl => state.text.clear(),
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                state.text.push(c)
            }
            _ => {}
        }
    }

    /// Connects again, trusting the key shown; a folder that was to open still does.
    fn trust_host_key(&mut self) {
        let Mode::HostKey(state) = std::mem::take(&mut self.mode) else {
            return;
        };
        let (Some(conn), Some(askpass)) = (&mut self.remote.connection, &self.remote.askpass)
        else {
            return;
        };
        if conn.destination() != state.destination {
            return;
        }
        askpass.trust(&state.destination, state.key);
        conn.connect();
    }

    /// Keys of the password popup: Enter goes on with it, Esc gives up.
    pub(crate) fn handle_password_key(&mut self, key: KeyEvent) {
        let Mode::Password(state) = &mut self.mode else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.give_up_login(),
            KeyCode::Enter if !state.text.is_empty() || state.may_be_empty() => self.use_password(),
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

    /// Gives the code typed to the `ssh` that waits, or connects again with the password; a folder that was to open still does.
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
        match state.secret {
            Secret::Once(asked) => return askpass.give_code(&asked, Some(state.text)),
            Secret::Kept(wanted) if wanted.passphrase => {
                askpass.set_passphrase(&state.destination, &wanted.who, state.text)
            }
            Secret::Kept(wanted) => askpass.set(&state.destination, &wanted.who, state.text),
        }
        conn.connect();
    }

    /// Closes the popup without an answer.
    pub(crate) fn give_up_login(&mut self) {
        if let (
            Mode::Password(PasswordState {
                secret: Secret::Once(asked),
                ..
            }),
            Some(askpass),
        ) = (std::mem::take(&mut self.mode), &self.remote.askpass)
        {
            askpass.give_code(&asked, None);
        }
        self.cancel_login();
    }

    /// No answer: the status line goes on saying what the login needs, and nothing opens by itself
    /// later.
    pub(crate) fn cancel_login(&mut self) {
        self.remote.cancel_opening();
    }
}
