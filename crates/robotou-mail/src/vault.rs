//! The account vault: the accounts and their passwords or tokens as JSON, sealed with a
//! passphrase in the same format as the OTP vault ([`robotou_otp::ente`]), but a file and a
//! passphrase of its own. The secrets never touch the disk unencrypted.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use robotou_otp::ente::{self, Cost, SealKey};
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
        let contents: Contents =
            serde_json::from_str(&plain).map_err(|e| VaultError::Content(e.to_string()))?;
        Ok(Self {
            path: path.to_path_buf(),
            seal,
            accounts: contents.accounts,
        })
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
}
