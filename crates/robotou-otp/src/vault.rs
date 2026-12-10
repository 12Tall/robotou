//! The code vault: one file in Ente's encrypted export format (see [`crate::ente`]), so it can
//! also be imported into Ente Auth with the same passphrase. It is decrypted once with the
//! passphrase; the key stays in memory to write changes back; the codes never touch the disk
//! unencrypted.

use robotou_core::t;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::ente::{self, Cost, SealKey};
use crate::keyring::Unlocked;
use crate::uri::{parse_lines, Entry, UriError};

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error(transparent)]
    Ente(#[from] ente::Error),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{}", t!("a vault already exists at {path}", path = .0.display()))]
    Exists(PathBuf),
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> VaultError + '_ {
    move |source| VaultError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// An unlocked vault.
pub struct Vault {
    path: PathBuf,
    seal: SealKey,
    pub entries: Vec<Entry>,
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
            entries: Vec::new(),
        };
        vault.save()?;
        Ok(vault)
    }

    /// Opens the vault at `path`. Lines that are not valid codes are returned with their line
    /// numbers and are dropped at the next save.
    pub fn open(
        path: &Path,
        passphrase: &str,
    ) -> Result<(Self, Vec<(usize, UriError)>), VaultError> {
        let text = Zeroizing::new(std::fs::read_to_string(path).map_err(io(path))?);
        let (plain, seal) = ente::open(&text, passphrase)?;
        let (entries, errors) = parse_lines(&plain);
        Ok((
            Self {
                path: path.to_path_buf(),
                seal,
                entries,
            },
            errors,
        ))
    }

    /// Makes a new, empty vault at `path` sealed with `seal` (the shared passphrase's key).
    pub fn create_with_key(path: &Path, seal: SealKey) -> Result<Self, VaultError> {
        if path.exists() {
            return Err(VaultError::Exists(path.to_path_buf()));
        }
        let vault = Self {
            path: path.to_path_buf(),
            seal,
            entries: Vec::new(),
        };
        vault.save()?;
        Ok(vault)
    }

    /// Opens the vault at `path` with an unlocked key: at once when it was sealed with that
    /// key; otherwise with its passphrase, then sealed again with the key so it opens at once
    /// next time.
    pub fn open_unlocked(path: &Path, unlocked: &Unlocked) -> Result<Opened, VaultError> {
        let text = Zeroizing::new(std::fs::read_to_string(path).map_err(io(path))?);
        match ente::open_with_key(&text, &unlocked.key) {
            Ok(plain) => {
                let (entries, errors) = parse_lines(&plain);
                Ok((
                    Self {
                        path: path.to_path_buf(),
                        seal: unlocked.key.clone(),
                        entries,
                    },
                    errors,
                ))
            }
            Err(ente::Error::OtherKey) => {
                let (mut vault, errors) = Self::open(path, &unlocked.passphrase)?;
                vault.rekey(unlocked.key.clone())?;
                Ok((vault, errors))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The key it is sealed with.
    pub fn key(&self) -> &SealKey {
        &self.seal
    }

    /// Verifies `passphrase` directly against the vault's key derivation parameters (Argon2id),
    /// without consulting any keyring or cached passphrase.
    pub fn verify_passphrase(&self, passphrase: &str) -> Result<(), VaultError> {
        self.seal.verify_passphrase(passphrase).map_err(Into::into)
    }

    /// Seals the vault with `seal` from now on, and saves it so.
    pub fn rekey(&mut self, seal: SealKey) -> Result<(), VaultError> {
        self.seal = seal;
        self.save()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Encrypts the entries and replaces the file: written beside it, readable by the owner
    /// only, then renamed over it so a crash leaves the old or the new vault, never half.
    pub fn save(&self) -> Result<(), VaultError> {
        let mut plain = Zeroizing::new(String::new());
        for e in &self.entries {
            plain.push_str(&e.to_uri());
            plain.push('\n');
        }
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

    /// Adds entries that are not there yet (same secret, kind, issuer and account) and returns
    /// how many were new.
    pub fn merge(&mut self, entries: Vec<Entry>) -> usize {
        let before = self.entries.len();
        for e in entries {
            let same = |o: &Entry| {
                o.params.secret == e.params.secret
                    && o.params.kind == e.params.kind
                    && o.issuer == e.issuer
                    && o.account == e.account
            };
            if !self.entries.iter().any(same) {
                self.entries.push(e);
            }
        }
        self.entries.len() - before
    }
}

/// The key of the sealed file at `path` (either vault), from its passphrase: what a vault not
/// made yet is sealed with, so one passphrase opens both.
pub fn key_of(path: &Path, passphrase: &str) -> Result<SealKey, VaultError> {
    let text = Zeroizing::new(std::fs::read_to_string(path).map_err(io(path))?);
    Ok(ente::open(&text, passphrase)?.1)
}

/// An opened vault, and the lines that were not codes (with line numbers).
pub type Opened = (Vault, Vec<(usize, UriError)>);

/// The codes read from a file, and the lines that were not codes (with line numbers).
pub type Decoded = (Vec<Entry>, Vec<(usize, UriError)>);

/// What an import file holds, before any password.
pub enum ImportFile {
    /// A list of otpauth URIs (Ente's plain export, and most other apps').
    Plain(Zeroizing<String>),
    /// An Ente encrypted export: needs its export password.
    Encrypted(Zeroizing<String>),
}

impl ImportFile {
    pub fn read(path: &Path) -> Result<Self, VaultError> {
        let text = Zeroizing::new(std::fs::read_to_string(path).map_err(io(path))?);
        Ok(if ente::is_encrypted(&text) {
            Self::Encrypted(text)
        } else {
            Self::Plain(text)
        })
    }

    /// The codes in the file; `password` is used only for an encrypted export.
    pub fn entries(&self, password: &str) -> Result<Decoded, VaultError> {
        Ok(match self {
            Self::Plain(text) => parse_lines(text),
            Self::Encrypted(text) => parse_lines(&ente::open(text, password)?.0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_save_open_merge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codes.json");
        let mut v = Vault::create(&path, "pass", Cost::MIN).unwrap();
        assert!(matches!(
            Vault::create(&path, "pass", Cost::MIN),
            Err(VaultError::Exists(_))
        ));
        let (entries, _) =
            parse_lines("otpauth://totp/A:x?secret=JBSWY3DP\notpauth://totp/B:y?secret=GEZDGNBV\n");
        assert_eq!(v.merge(entries.clone()), 2);
        assert_eq!(v.merge(entries), 0);
        v.save().unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains("JBSWY3DP"),
            "secrets are not on disk in clear"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let (again, errors) = Vault::open(&path, "pass").unwrap();
        assert!(errors.is_empty());
        assert_eq!(again.entries, v.entries);
        assert!(matches!(
            Vault::open(&path, "wrong"),
            Err(VaultError::Ente(ente::Error::WrongPassword))
        ));
    }

    #[test]
    fn verify_passphrase_accepts_real_and_rejects_wrong() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codes.json");
        let v = Vault::create(&path, "real vault pass", Cost::MIN).unwrap();
        assert!(v.verify_passphrase("real vault pass").is_ok());
        assert!(matches!(
            v.verify_passphrase("wrong pass"),
            Err(VaultError::Ente(ente::Error::WrongPassword))
        ));
        let (reopened, _) = Vault::open(&path, "real vault pass").unwrap();
        assert!(reopened.verify_passphrase("real vault pass").is_ok());
        assert!(matches!(
            reopened.verify_passphrase("real vault pass "),
            Err(VaultError::Ente(ente::Error::WrongPassword))
        ));
    }

    #[test]
    fn note_and_tags_round_trip_through_encrypted_vault() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codes.json");
        let mut v = Vault::create(&path, "vault pass", Cost::MIN).unwrap();
        let mut entry = Entry::parse(
            "otpauth://totp/GitHub:alice?secret=JBSWY3DPEHPK3PXP&issuer=GitHub&codeDisplay=%7B%22pinned%22%3Atrue%7D",
        )
        .unwrap();
        entry.set_note(Some("recovery: 1111-2222 & #backup+1\nline 2"));
        entry.set_tags(["Work", " cloud ", "work", ""]);
        v.entries.push(entry);
        v.save().unwrap();

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains("recovery:"),
            "notes must be encrypted on disk"
        );
        assert!(!on_disk.contains("cloud"), "tags must be encrypted on disk");

        let (reopened, errors) = Vault::open(&path, "vault pass").unwrap();
        assert!(errors.is_empty());
        assert_eq!(reopened.entries.len(), 1);
        let e = &reopened.entries[0];
        assert_eq!(
            e.note().as_deref().map(String::as_str),
            Some("recovery: 1111-2222 & #backup+1\nline 2")
        );
        assert_eq!(e.tags(), vec!["Work".to_string(), "cloud".to_string()]);
        let raw = e
            .extra
            .iter()
            .find(|(k, _)| k == "codeDisplay")
            .map(|(_, v)| v.as_str())
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed["pinned"], serde_json::Value::Bool(true));
    }
}
