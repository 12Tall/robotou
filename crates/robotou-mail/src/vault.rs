//! The account vault: the accounts and their passwords or tokens as JSON, sealed in the same
//! format as the OTP vault ([`robotou_otp::ente`]) and, once unlocked through the shared
//! [`robotou_otp::Keyring`], with the same key: a file of its own, one passphrase for both.
//! The secrets never touch the disk unencrypted.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use robotou_otp::ente::{self, Cost, SealKey};
use robotou_otp::Unlocked;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::account::Account;

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error(transparent)]
    Seal(#[from] ente::Error),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("a vault already exists at {0}")]
    Exists(PathBuf),
    #[error("the vault holds something other than accounts: {0}")]
    Content(String),
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> VaultError + '_ {
    move |source| VaultError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Contents {
    #[serde(default)]
    accounts: Vec<Account>,
}

/// An unlocked account vault.
pub struct Vault {
    path: PathBuf,
    seal: SealKey,
    pub accounts: Vec<Account>,
}

impl Vault {
    /// Makes a new, empty vault at `path` and writes it.
    pub fn create(path: &Path, passphrase: &str, cost: Cost) -> Result<Self, VaultError> {
        if path.exists() {
            return Err(VaultError::Exists(path.to_path_buf()));
        }
        let vault = Self {
            path: path.to_path_buf(),
            seal: SealKey::new(passphrase, cost)?,
            accounts: Vec::new(),
        };
        vault.save()?;
        Ok(vault)
    }

    /// Opens the vault at `path` with its passphrase.
    pub fn open(path: &Path, passphrase: &str) -> Result<Self, VaultError> {
        let text = Zeroizing::new(std::fs::read_to_string(path).map_err(io(path))?);
        let (plain, seal) = ente::open(&text, passphrase)?;
        Self::read(path, &plain, seal)
    }

    /// Makes a new, empty vault at `path` sealed with `seal` (the shared passphrase's key).
    pub fn create_with_key(path: &Path, seal: SealKey) -> Result<Self, VaultError> {
        if path.exists() {
            return Err(VaultError::Exists(path.to_path_buf()));
        }
        let vault = Self {
            path: path.to_path_buf(),
            seal,
            accounts: Vec::new(),
        };
        vault.save()?;
        Ok(vault)
    }

    /// Opens the vault at `path` with an unlocked key: at once when it was sealed with that
    /// key; otherwise with the passphrase, then sealed again with the key. A vault made with a
    /// passphrase of its own refuses here ([`ente::Error::WrongPassword`]) until
    /// [`Vault::open`] with that passphrase and [`Vault::rekey`] join it.
    pub fn open_unlocked(path: &Path, unlocked: &Unlocked) -> Result<Self, VaultError> {
        let text = Zeroizing::new(std::fs::read_to_string(path).map_err(io(path))?);
        match ente::open_with_key(&text, &unlocked.key) {
            Ok(plain) => Self::read(path, &plain, unlocked.key.clone()),
            Err(ente::Error::OtherKey) => {
                let mut vault = Self::open(path, &unlocked.passphrase)?;
                vault.rekey(unlocked.key.clone())?;
                Ok(vault)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn read(path: &Path, plain: &str, seal: SealKey) -> Result<Self, VaultError> {
        let contents: Contents =
            serde_json::from_str(plain).map_err(|e| VaultError::Content(e.to_string()))?;
        Ok(Self {
            path: path.to_path_buf(),
            seal,
            accounts: contents.accounts,
        })
    }

    /// The key it is sealed with.
    pub fn key(&self) -> &SealKey {
        &self.seal
    }

    /// Seals the vault with `seal` from now on, and saves it so.
    pub fn rekey(&mut self, seal: SealKey) -> Result<(), VaultError> {
        self.seal = seal;
        self.save()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Encrypts the accounts and replaces the file: written beside it, readable by the owner
    /// only, then renamed over it, so a crash leaves the old or the new vault, never half.
    pub fn save(&self) -> Result<(), VaultError> {
        #[derive(Serialize)]
        struct Out<'a> {
            accounts: &'a [Account],
        }
        let plain = Zeroizing::new(
            serde_json::to_string(&Out {
                accounts: &self.accounts,
            })
            .expect("accounts serialise"),
        );
        let file = self.seal.seal(plain.as_bytes());
        let dir = self.path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(io(dir))?;
        let tmp = self.path.with_extension("tmp");
        {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut f = options.open(&tmp).map_err(io(&tmp))?;
            f.write_all(file.as_bytes()).map_err(io(&tmp))?;
            f.sync_all().map_err(io(&tmp))?;
        }
        std::fs::rename(&tmp, &self.path).map_err(io(&self.path))?;
        Ok(())
    }
}

impl Vault {
    // Read-only identity check. Never migrate or rekey on behalf of a timer.
    pub(crate) fn accounts_with_key(path: &Path, key: &SealKey) -> Option<Vec<Account>> {
        let sealed = std::fs::read_to_string(path).ok()?;
        let plain = ente::open_with_key(&sealed, key).ok()?;
        Some(serde_json::from_str::<Contents>(&plain).ok()?.accounts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::Auth;
    use crate::net::{Security, Server};

    fn account(address: &str) -> Account {
        Account {
            address: address.into(),
            display_name: "Me".into(),
            login: address.into(),
            imap: Server::new("imap.example.com", 993, Security::Tls),
            smtp: Server::new("smtp.example.com", 465, Security::Tls),
            auth: Auth::Password {
                password: Zeroizing::new("app-password-123".into()),
            },
        }
    }

    #[test]
    fn accounts_are_sealed_and_open_with_the_passphrase_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mail/accounts.json");
        let mut vault = Vault::create(&path, "long passphrase", Cost::MIN).unwrap();
        assert!(
            Vault::create(&path, "x", Cost::MIN).is_err(),
            "not overwritten"
        );
        vault.accounts.push(account("me@example.com"));
        vault.save().unwrap();

        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("app-password-123") && !disk.contains("me@example.com"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(Vault::open(&path, "wrong").is_err());
        let opened = Vault::open(&path, "long passphrase").unwrap();
        assert_eq!(opened.accounts.len(), 1);
        assert_eq!(opened.accounts[0].address, "me@example.com");
        match &opened.accounts[0].auth {
            Auth::Password { password } => assert_eq!(password.as_str(), "app-password-123"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn one_passphrase_opens_both_vaults_and_an_older_one_joins_it() {
        let dir = tempfile::tempdir().unwrap();
        let otp = dir.path().join("otp");
        let mail = dir.path().join("mail");
        let codes = robotou_otp::Vault::create(&otp, "shared phrase", Cost::MIN).unwrap();
        let unlocked = Unlocked {
            key: codes.key().clone(),
            passphrase: Zeroizing::new("shared phrase".into()),
        };
        // Made with the key: opens with it, no passphrase asked.
        let mut v = Vault::create_with_key(&mail, unlocked.key.clone()).unwrap();
        v.accounts.push(account("a@example.com"));
        v.save().unwrap();
        assert_eq!(
            Vault::open_unlocked(&mail, &unlocked)
                .unwrap()
                .accounts
                .len(),
            1
        );
        assert_eq!(
            Vault::open(&mail, "shared phrase").unwrap().accounts.len(),
            1
        );
        // An older vault, same passphrase but its own salt: opened, then sealed with the key.
        std::fs::remove_file(&mail).unwrap();
        Vault::create(&mail, "shared phrase", Cost::MIN).unwrap();
        let text = std::fs::read_to_string(&mail).unwrap();
        assert!(matches!(
            ente::open_with_key(&text, &unlocked.key),
            Err(ente::Error::OtherKey)
        ));
        Vault::open_unlocked(&mail, &unlocked).unwrap();
        let text = std::fs::read_to_string(&mail).unwrap();
        ente::open_with_key(&text, &unlocked.key).unwrap();
        // Another passphrase: refused until opened with it and joined.
        std::fs::remove_file(&mail).unwrap();
        Vault::create(&mail, "mail's own", Cost::MIN).unwrap();
        assert!(matches!(
            Vault::open_unlocked(&mail, &unlocked),
            Err(VaultError::Seal(ente::Error::WrongPassword))
        ));
        let mut v = Vault::open(&mail, "mail's own").unwrap();
        v.rekey(unlocked.key.clone()).unwrap();
        Vault::open_unlocked(&mail, &unlocked).unwrap();
        assert!(Vault::open(&mail, "mail's own").is_err());
    }
}
