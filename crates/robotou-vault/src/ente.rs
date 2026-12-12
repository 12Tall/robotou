//! Ente Auth's encrypted export, also the format of robotou's own code vault:
//!
//! ```json
//! {"version": 1,
//!  "kdfParams": {"memLimit": 268435456, "opsLimit": 16, "salt": "<base64, 16 bytes>"},
//!  "encryptedData": "<base64>", "encryptionNonce": "<base64, 24-byte header>"}
//! ```
//!
//! The key is Argon2id v1.3 of the password (UTF-8), 32 bytes, `memLimit` bytes of memory and
//! `opsLimit` passes, as libsodium's `crypto_pwhash`. The data is one libsodium
//! `crypto_secretstream_xchacha20poly1305` message whose header is `encryptionNonce`. Inside are
//! otpauth URIs, one per line. Base64 is the standard alphabet with padding.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use crypto_secretstream::{Header, Key, PullStream, PushStream, Stream, Tag};
use robotou_core::t;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Argon2id cost: bytes of memory and passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cost {
    pub mem_limit: u64,
    pub ops_limit: u32,
}

impl Cost {
    /// libsodium's MODERATE: 256 MiB, 3 passes (about a second). The vault's default.
    pub const MODERATE: Cost = Cost {
        mem_limit: 268_435_456,
        ops_limit: 3,
    };
    /// The least libsodium accepts; for tests only.
    pub const MIN: Cost = Cost {
        mem_limit: 8192,
        ops_limit: 1,
    };

    /// The limits Ente's reader enforces, so a hostile file cannot ask for terabytes.
    fn check(self) -> Result<(), Error> {
        const MAX_MEM: u64 = 4 * 1_073_741_824;
        let ok = self.mem_limit >= 8192
            && self.mem_limit.is_multiple_of(1024)
            && self.ops_limit >= 1
            && self.mem_limit <= MAX_MEM
            && self.mem_limit.saturating_mul(u64::from(self.ops_limit)) <= MAX_MEM * 4;
        if ok {
            Ok(())
        } else {
            Err(Error::Format(t!("key derivation limits out of range")))
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", t!("not an Ente encrypted export: {why}", why = .0))]
    Format(String),
    #[error("{}", t!("unsupported export version {version}", version = .0))]
    Version(u32),
    #[error("{}", t!("wrong password, or the file is damaged"))]
    WrongPassword,
    #[error("{}", t!("the decrypted data is not text"))]
    NotText,
    /// Sealed with another passphrase or salt than the key given.
    #[error("{}", t!("sealed with another key"))]
    OtherKey,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KdfParams {
    mem_limit: u64,
    ops_limit: u32,
    salt: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Backup {
    version: u32,
    kdf_params: KdfParams,
    encrypted_data: String,
    encryption_nonce: String,
}

/// A password-derived key with what made it, so data can be encrypted again without the
/// password (and without the second of Argon2 that deriving costs).
#[derive(Clone)]
pub struct SealKey {
    key: Zeroizing<[u8; 32]>,
    salt: [u8; 16],
    cost: Cost,
}

impl SealKey {
    /// Derives a key with a fresh random salt.
    pub fn new(password: &str, cost: Cost) -> Result<Self, Error> {
        let mut salt = [0u8; 16];
        getrandom::getrandom(&mut salt).expect("the OS gives random bytes");
        Self::derive(password, salt, cost)
    }

    fn derive(password: &str, salt: [u8; 16], cost: Cost) -> Result<Self, Error> {
        cost.check()?;
        let params =
            argon2::Params::new((cost.mem_limit / 1024) as u32, cost.ops_limit, 1, Some(32))
                .map_err(|_| Error::Format(t!("key derivation limits out of range")))?;
        let argon =
            argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
        let mut key = Zeroizing::new([0u8; 32]);
        argon
            .hash_password_into(password.as_bytes(), &salt, key.as_mut())
            .map_err(|_| Error::Format(t!("key derivation failed")))?;
        Ok(Self { key, salt, cost })
    }

    /// Encrypts `plain` into an export file's JSON.
    pub fn seal(&self, plain: &[u8]) -> String {
        let key = Key::from(*self.key);
        let (header, mut stream) = PushStream::init(rand_core::OsRng, &key);
        let mut data = plain.to_vec();
        stream
            .push(&mut data, &[], Tag::Final)
            .expect("a Vec grows to fit the tag");
        let backup = Backup {
            version: 1,
            kdf_params: KdfParams {
                mem_limit: self.cost.mem_limit,
                ops_limit: self.cost.ops_limit,
                salt: STANDARD.encode(self.salt),
            },
            encrypted_data: STANDARD.encode(&data),
            encryption_nonce: STANDARD.encode(header.as_ref()),
        };
        serde_json::to_string_pretty(&backup).expect("plain struct serialises")
    }

    /// Verifies `password` directly by deriving the Argon2id key with this seal's salt and cost,
    /// without consulting any keyring or cached passphrase.
    pub fn verify_passphrase(&self, password: &str) -> Result<(), Error> {
        let derived = Self::derive(password, self.salt, self.cost)?;
        if ct_eq(&self.key, &derived.key) {
            Ok(())
        } else {
            Err(Error::WrongPassword)
        }
    }
}

fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Whether `text` looks like an encrypted export (rather than a list of URIs).
pub fn is_encrypted(text: &str) -> bool {
    serde_json::from_str::<Backup>(text).is_ok()
}

/// Opens an encrypted export: the URIs inside, and the key to seal it again.
pub fn open(text: &str, password: &str) -> Result<(Zeroizing<String>, SealKey), Error> {
    let (salt, cost, header, data) = parts(text)?;
    let seal = SealKey::derive(password, salt, cost)?;
    let text = unseal(header, data, &seal)?;
    Ok((text, seal))
}

/// Opens a file sealed with `seal` (the same passphrase, salt and cost), without deriving a key
/// again. [`Error::OtherKey`] when it was sealed with another salt or cost.
pub fn open_with_key(text: &str, seal: &SealKey) -> Result<Zeroizing<String>, Error> {
    let (salt, cost, header, data) = parts(text)?;
    if salt != seal.salt || cost != seal.cost {
        return Err(Error::OtherKey);
    }
    unseal(header, data, seal)
}

#[allow(clippy::type_complexity)]
fn parts(text: &str) -> Result<([u8; 16], Cost, Header, Vec<u8>), Error> {
    let backup: Backup =
        serde_json::from_str(text).map_err(|_| Error::Format(t!("not the expected JSON")))?;
    if backup.version != 1 {
        return Err(Error::Version(backup.version));
    }
    let b64 = |s: &str, what: String| STANDARD.decode(s.trim()).map_err(|_| Error::Format(what));
    let salt: [u8; 16] = b64(&backup.kdf_params.salt, t!("salt is not base64"))?
        .try_into()
        .map_err(|_| Error::Format(t!("salt is not 16 bytes")))?;
    let header =
        Header::try_from(b64(&backup.encryption_nonce, t!("nonce is not base64"))?.as_slice())
            .map_err(|_| Error::Format(t!("nonce is not 24 bytes")))?;
    let data = b64(&backup.encrypted_data, t!("data is not base64"))?;
    if data.len() < Stream::ABYTES {
        return Err(Error::Format(t!("data too short")));
    }
    let cost = Cost {
        mem_limit: backup.kdf_params.mem_limit,
        ops_limit: backup.kdf_params.ops_limit,
    };
    Ok((salt, cost, header, data))
}

fn unseal(header: Header, mut data: Vec<u8>, seal: &SealKey) -> Result<Zeroizing<String>, Error> {
    let key = Key::from(*seal.key);
    // Exports from before November 2025 may lack the final tag, so any tag is accepted.
    PullStream::init(header, &key)
        .pull(&mut data, &[])
        .map_err(|_| Error::WrongPassword)?;
    let plain = Zeroizing::new(data);
    let text = std::str::from_utf8(&plain).map_err(|_| Error::NotText)?;
    Ok(Zeroizing::new(text.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_then_open_gives_the_text_back() {
        let seal = SealKey::new("pw", Cost::MIN).unwrap();
        let file = seal.seal(b"otpauth://totp/a?secret=JBSWY3DP\n");
        assert!(is_encrypted(&file));
        let (text, again) = open(&file, "pw").unwrap();
        assert_eq!(&*text, "otpauth://totp/a?secret=JBSWY3DP\n");
        assert_eq!(*again.key, *seal.key);
        assert!(matches!(open(&file, "nope"), Err(Error::WrongPassword)));
    }

    #[test]
    fn refuses_hostile_limits_and_bad_versions() {
        let seal = SealKey::new("pw", Cost::MIN).unwrap();
        let file = seal.seal(b"x");
        let mut v: serde_json::Value = serde_json::from_str(&file).unwrap();
        v["kdfParams"]["memLimit"] = (1u64 << 40).into();
        assert!(matches!(open(&v.to_string(), "pw"), Err(Error::Format(_))));
        v["version"] = 2.into();
        assert!(matches!(open(&v.to_string(), "pw"), Err(Error::Version(2))));
        assert!(!is_encrypted("otpauth://totp/a?secret=JBSWY3DP"));
    }

    #[test]
    fn verify_passphrase_checks_against_derived_key() {
        let seal = SealKey::new("secret phrase", Cost::MIN).unwrap();
        assert!(seal.verify_passphrase("secret phrase").is_ok());
        assert!(matches!(
            seal.verify_passphrase("wrong phrase"),
            Err(Error::WrongPassword)
        ));
        assert!(matches!(
            seal.verify_passphrase(""),
            Err(Error::WrongPassword)
        ));
    }
}
