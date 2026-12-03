//! One-time codes: HOTP (RFC 4226), TOTP (RFC 6238) and Steam Guard's five-letter codes.

use hmac::{Hmac, Mac};
use zeroize::Zeroizing;

/// The hash under the HMAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Algorithm {
    #[default]
    Sha1,
    Sha256,
    Sha512,
}

impl Algorithm {
    /// Reads `SHA1`, `sha256`, and the `Algorithm.sha512` form older Ente exports carry.
    pub fn parse(text: &str) -> Option<Self> {
        // `SHA256`, `sha-256`, `SHA_256` and Ente's `Algorithm.sha256` are the same.
        let lower = text.trim().to_ascii_lowercase().replace(['-', '_'], "");
        let name = lower.strip_prefix("algorithm.").unwrap_or(&lower);
        match name {
            "sha1" => Some(Self::Sha1),
            "sha256" => Some(Self::Sha256),
            "sha512" => Some(Self::Sha512),
            _ => None,
        }
    }

    /// The name otpauth URIs use.
    pub fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA1",
            Self::Sha256 => "SHA256",
            Self::Sha512 => "SHA512",
        }
    }
}

/// How the code is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Time based: the counter is the Unix time divided by the period.
    Totp,
    /// Counter based: the counter is stored and moves on when a code is used.
    Hotp,
    /// Steam Guard: TOTP with SHA1 and a 30 s period, shown as five letters and digits.
    Steam,
}

/// What a code needs: the secret and how to turn a counter into digits.
#[derive(Clone, PartialEq, Eq)]
pub struct Params {
    pub kind: Kind,
    /// The decoded (not base32) secret.
    pub secret: Zeroizing<Vec<u8>>,
    pub algorithm: Algorithm,
    /// 6 to 10 for TOTP and HOTP; Steam always shows 5 characters.
    pub digits: u32,
    /// Seconds per code for TOTP; Steam is always 30.
    pub period: u64,
    /// The next HOTP counter.
    pub counter: u64,
}

impl std::fmt::Debug for Params {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the secret.
        f.debug_struct("Params")
            .field("kind", &self.kind)
            .field("algorithm", &self.algorithm)
            .field("digits", &self.digits)
            .field("period", &self.period)
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

const STEAM_CHARS: &[u8] = b"23456789BCDFGHJKMNPQRTVWXY";

impl Params {
    /// Seconds per code: the period for TOTP, 30 for Steam, `None` for HOTP.
    pub fn period(&self) -> Option<u64> {
        match self.kind {
            Kind::Totp => Some(self.period.max(1)),
            Kind::Steam => Some(30),
            Kind::Hotp => None,
        }
    }

    /// The code at `unix` seconds (HOTP: at its stored counter).
    pub fn code(&self, unix: u64) -> String {
        let counter = match self.period() {
            Some(period) => unix / period,
            None => self.counter,
        };
        let algorithm = if self.kind == Kind::Steam {
            Algorithm::Sha1
        } else {
            self.algorithm
        };
        let value = truncate(&hmac(algorithm, &self.secret, counter));
        if self.kind == Kind::Steam {
            let mut value = value;
            let mut out = String::with_capacity(5);
            for _ in 0..5 {
                out.push(STEAM_CHARS[(value % STEAM_CHARS.len() as u32) as usize] as char);
                value /= STEAM_CHARS.len() as u32;
            }
            return out;
        }
        let digits = self.digits.clamp(1, 10);
        let value = u64::from(value) % 10u64.pow(digits);
        format!("{value:0width$}", width = digits as usize)
    }

    /// Seconds until the code at `unix` changes; `None` for HOTP.
    pub fn remaining(&self, unix: u64) -> Option<u64> {
        self.period().map(|p| p - unix % p)
    }
}

fn hmac(algorithm: Algorithm, key: &[u8], counter: u64) -> Vec<u8> {
    let msg = counter.to_be_bytes();
    macro_rules! run {
        ($hash:ty) => {{
            let mut mac = <Hmac<$hash>>::new_from_slice(key).expect("HMAC takes any key length");
            mac.update(&msg);
            mac.finalize().into_bytes().to_vec()
        }};
    }
    match algorithm {
        Algorithm::Sha1 => run!(sha1::Sha1),
        Algorithm::Sha256 => run!(sha2::Sha256),
        Algorithm::Sha512 => run!(sha2::Sha512),
    }
}

/// RFC 4226 dynamic truncation: 31 bits from the offset the last nibble names.
fn truncate(mac: &[u8]) -> u32 {
    let offset = (mac[mac.len() - 1] & 0x0f) as usize;
    u32::from_be_bytes([
        mac[offset] & 0x7f,
        mac[offset + 1],
        mac[offset + 2],
        mac[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(kind: Kind, secret: &[u8], algorithm: Algorithm, digits: u32) -> Params {
        Params {
            kind,
            secret: Zeroizing::new(secret.to_vec()),
            algorithm,
            digits,
            period: 30,
            counter: 0,
        }
    }

    #[test]
    fn rfc4226_hotp_vectors() {
        let expected = [
            "755224", "287082", "359152", "969429", "338314", "254676", "287922", "162583",
            "399871", "520489",
        ];
        let mut p = params(Kind::Hotp, b"12345678901234567890", Algorithm::Sha1, 6);
        for (counter, code) in expected.iter().enumerate() {
            p.counter = counter as u64;
            assert_eq!(p.code(0), *code, "counter {counter}");
        }
        assert_eq!(p.remaining(0), None);
    }

    #[test]
    fn rfc6238_totp_vectors() {
        let sha1 = b"12345678901234567890".as_slice();
        let sha256 = b"12345678901234567890123456789012".as_slice();
        let sha512 = b"1234567890123456789012345678901234567890123456789012345678901234".as_slice();
        let cases: [(u64, &str, &str, &str); 6] = [
            (59, "94287082", "46119246", "90693936"),
            (1111111109, "07081804", "68084774", "25091201"),
            (1111111111, "14050471", "67062674", "99943326"),
            (1234567890, "89005924", "91819424", "93441116"),
            (2000000000, "69279037", "90698825", "38618901"),
            (20000000000, "65353130", "77737706", "47863826"),
        ];
        for (time, c1, c256, c512) in cases {
            assert_eq!(params(Kind::Totp, sha1, Algorithm::Sha1, 8).code(time), c1);
            assert_eq!(
                params(Kind::Totp, sha256, Algorithm::Sha256, 8).code(time),
                c256
            );
            assert_eq!(
                params(Kind::Totp, sha512, Algorithm::Sha512, 8).code(time),
                c512
            );
        }
    }

    #[test]
    fn remaining_counts_down_to_the_next_period() {
        let p = params(Kind::Totp, b"k", Algorithm::Sha1, 6);
        assert_eq!(p.remaining(60), Some(30));
        assert_eq!(p.remaining(89), Some(1));
    }

    #[test]
    fn algorithm_names() {
        assert_eq!(Algorithm::parse("SHA256"), Some(Algorithm::Sha256));
        assert_eq!(
            Algorithm::parse("Algorithm.sha512"),
            Some(Algorithm::Sha512)
        );
        assert_eq!(Algorithm::parse("md5"), None);
    }

    #[test]
    fn debug_never_shows_the_secret() {
        let p = params(Kind::Totp, b"hunter2-secret", Algorithm::Sha1, 6);
        assert!(!format!("{p:?}").contains("hunter2"));
    }
}
