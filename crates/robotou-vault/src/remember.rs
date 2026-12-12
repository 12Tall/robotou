//! Remembered vault passphrases in the platform credential store.

use zeroize::Zeroizing;

use crate::PassphraseStore;

/// The entry's service and user, as the store lists them.
const SERVICE: &str = "robotou";
const USER: &str = "vault passphrase";

/// The system credential-store implementation shared by every private vault.
pub struct SystemStore;

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, USER).map_err(|error| error.to_string())
}

impl PassphraseStore for SystemStore {
    fn load(&self) -> Result<Option<Zeroizing<String>>, String> {
        match entry()?.get_password() {
            Ok(passphrase) => Ok(Some(Zeroizing::new(passphrase))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn save(&self, passphrase: &str) -> Result<(), String> {
        entry()?
            .set_password(passphrase)
            .map_err(|error| error.to_string())
    }

    fn forget(&self) -> Result<(), String> {
        match entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Whether `[vault] remember` allows the passphrase to be stored. It defaults to true.
pub fn enabled(config_text: &str) -> bool {
    toml::from_str::<toml::Table>(config_text)
        .ok()
        .and_then(|table| table.get("vault")?.get("remember")?.as_bool())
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
