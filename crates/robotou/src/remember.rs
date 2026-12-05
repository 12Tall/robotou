//! The vaults' passphrase (2FA codes and mail accounts) remembered in the system's credential
//! store: Windows Credential Manager, or the Secret Service on Linux (GNOME Keyring, KWallet).
//! Where there is none (a headless box, an SSH session without a session bus), every call
//! fails and the passphrase is asked as before. See `robotou_otp::keyring`.

use robotou_otp::PassphraseStore;
use zeroize::Zeroizing;

/// The entry's service and user, as the store lists them.
const SERVICE: &str = "robotou";
const USER: &str = "vault passphrase";

pub struct SystemStore;

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, USER).map_err(|e| e.to_string())
}

impl PassphraseStore for SystemStore {
    fn load(&self) -> Result<Option<Zeroizing<String>>, String> {
        match entry()?.get_password() {
            Ok(passphrase) => Ok(Some(Zeroizing::new(passphrase))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn save(&self, passphrase: &str) -> Result<(), String> {
        entry()?.set_password(passphrase).map_err(|e| e.to_string())
    }

    fn forget(&self) -> Result<(), String> {
        match entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Whether `config.toml` (its text) lets robotou remember the passphrase: `[vault] remember`,
/// on unless set to `false`. A file that does not parse leaves it on.
pub fn enabled(config_text: &str) -> bool {
    toml::from_str::<toml::Table>(config_text)
        .ok()
        .and_then(|t| t.get("vault")?.get("remember")?.as_bool())
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembering_is_on_unless_the_config_turns_it_off() {
        assert!(enabled(""));
        assert!(enabled("[vault]\nremember = true\n"));
        assert!(!enabled("[vault]\nremember = false\n"));
        assert!(enabled("not toml ["));
    }
}
