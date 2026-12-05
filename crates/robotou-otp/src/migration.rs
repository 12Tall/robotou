//! Google Authenticator's export: `otpauth-migration://offline?data=BASE64`, a protobuf
//! `MigrationPayload` whose field 1 repeats one `OtpParameters` per code:
//! secret (1, bytes), name (2), issuer (3), algorithm (4: 1 SHA1, 2 SHA256, 3 SHA512),
//! digits (5: 1 six, 2 eight), type (6: 1 HOTP, 2 TOTP), counter (7).

use base64::Engine;
use robotou_core::t;
use url::Url;
use zeroize::Zeroizing;

use crate::otp::{Algorithm, Kind, Params};
use crate::uri::{Entry, UriError};

/// The entries in one export URI.
pub fn parse(text: &str) -> Result<Vec<Entry>, UriError> {
    let url = Url::parse(text.trim()).map_err(|_| UriError::Migration(t!("not an address")))?;
    let data = url
        .query_pairs()
        .find(|(k, _)| k == "data")
        .map(|(_, v)| v.into_owned())
        .ok_or_else(|| UriError::Migration(t!("no data")))?;
    // Some QR readers turn `+` into a space.
    let data = data.trim().replace(' ', "+");
    let bytes = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(data.trim_end_matches('='))
            .or_else(|_| {
                base64::engine::general_purpose::STANDARD_NO_PAD.decode(data.trim_end_matches('='))
            })
            .or_else(|_| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(data.trim_end_matches('='))
            })
            .map_err(|_| UriError::Migration(t!("data is not base64")))?,
    );
    let mut entries = Vec::new();
    for (field, value) in fields(&bytes)? {
        if let (1, Value::Bytes(otp)) = (field, value) {
            entries.push(entry(otp)?);
        }
    }
    if entries.is_empty() {
        return Err(UriError::Migration(t!("no codes in it")));
    }
    Ok(entries)
}

fn entry(bytes: &[u8]) -> Result<Entry, UriError> {
    let mut secret = None;
    let mut name = String::new();
    let mut issuer = String::new();
    let (mut algorithm, mut digits, mut kind, mut counter) = (Algorithm::Sha1, 6, Kind::Totp, 0);
    for (field, value) in fields(bytes)? {
        match (field, value) {
            (1, Value::Bytes(b)) => secret = Some(Zeroizing::new(b.to_vec())),
            (2, Value::Bytes(b)) => name = String::from_utf8_lossy(b).into_owned(),
            (3, Value::Bytes(b)) => issuer = String::from_utf8_lossy(b).into_owned(),
            (4, Value::Int(n)) => {
                algorithm = match n {
                    0 | 1 => Algorithm::Sha1,
                    2 => Algorithm::Sha256,
                    3 => Algorithm::Sha512,
                    _ => return Err(UriError::Algorithm("MD5".into())),
                }
            }
            (5, Value::Int(n)) => digits = if n == 2 { 8 } else { 6 },
            (6, Value::Int(n)) => kind = if n == 1 { Kind::Hotp } else { Kind::Totp },
            (7, Value::Int(n)) => counter = n,
            _ => {}
        }
    }
    let secret = secret.filter(|s| !s.is_empty()).ok_or(UriError::NoSecret)?;
    let (label_issuer, account) = match name.split_once(':') {
        Some((i, a)) => (i.trim().to_string(), a.trim().to_string()),
        None => (String::new(), name.trim().to_string()),
    };
    let issuer = match issuer.trim() {
        "" => label_issuer,
        i => i.to_string(),
    };
    Ok(Entry {
        issuer,
        account,
        params: Params {
            kind,
            secret,
            algorithm,
            digits,
            period: 30,
            counter,
        },
        extra: Vec::new(),
    })
}

enum Value<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

/// The fields of one protobuf message, in order.
fn fields(mut bytes: &[u8]) -> Result<Vec<(u64, Value<'_>)>, UriError> {
    let bad = || UriError::Migration(t!("data is damaged"));
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let key = varint(&mut bytes).ok_or_else(bad)?;
        let value = match key & 7 {
            0 => Value::Int(varint(&mut bytes).ok_or_else(bad)?),
            1 | 5 => {
                let n = if key & 7 == 1 { 8 } else { 4 };
                bytes = bytes.get(n..).ok_or_else(bad)?;
                continue;
            }
            2 => {
                let len =
                    usize::try_from(varint(&mut bytes).ok_or_else(bad)?).map_err(|_| bad())?;
                let (value, rest) = (bytes.get(..len).ok_or_else(bad)?, &bytes[len..]);
                bytes = rest;
                Value::Bytes(value)
            }
            _ => return Err(bad()),
        };
        out.push((key >> 3, value));
    }
    Ok(out)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for i in 0..10 {
        let (&b, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(n: u8, bytes: &[u8]) -> Vec<u8> {
        let mut v = vec![(n << 3) | 2, bytes.len() as u8];
        v.extend_from_slice(bytes);
        v
    }

    #[test]
    fn reads_every_code_in_a_google_authenticator_export() {
        let mut a = field(1, b"Hello!\xde\xad\xbe\xef");
        a.extend(field(2, b"Example:alice@google.com"));
        a.extend(field(3, b"Example"));
        a.extend([4 << 3, 1, 5 << 3, 1, 6 << 3, 2]);
        let mut b = field(1, b"0123456789");
        b.extend(field(2, b"bob"));
        b.extend([4 << 3, 2, 5 << 3, 2, 6 << 3, 1, 7 << 3, 5]);
        let mut payload = field(1, &a);
        payload.extend(field(1, &b));
        payload.extend([2 << 3, 1, 3 << 3, 1, 4 << 3, 0]);
        let data = base64::engine::general_purpose::STANDARD.encode(&payload);
        let uri = format!(
            "otpauth-migration://offline?data={}",
            url::form_urlencoded::byte_serialize(data.as_bytes()).collect::<String>()
        );
        let entries = crate::parse_any(&uri).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].label(), "Example (alice@google.com)");
        assert_eq!(&*entries[0].secret_base32(), "JBSWY3DPEHPK3PXP");
        assert_eq!(entries[0].params.kind, Kind::Totp);
        assert_eq!(entries[1].label(), "bob");
        assert_eq!(
            (entries[1].params.kind, entries[1].params.algorithm),
            (Kind::Hotp, Algorithm::Sha256)
        );
        assert_eq!(
            (entries[1].params.digits, entries[1].params.counter),
            (8, 5)
        );
        // Damaged or empty data is refused, not read as nothing.
        assert!(parse("otpauth-migration://offline?data=CgE").is_err());
        assert!(parse("otpauth-migration://offline").is_err());
    }
}
