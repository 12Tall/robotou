//! `otpauth://` URIs, as Google Authenticator, Ente Auth and most other apps write them:
//! `otpauth://totp/Issuer:account?secret=BASE32&issuer=Issuer&algorithm=SHA1&digits=6&period=30`.
//! `otpauth://hotp/…&counter=N` and Ente's `otpauth://steam/…` are read too.

use data_encoding::BASE32_NOPAD;
use robotou_core::t;
use url::Url;
use zeroize::Zeroizing;

use crate::otp::{Algorithm, Kind, Params};

/// One account's 2FA code: who it is for and how to make it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The service, e.g. `GitHub`; may be empty.
    pub issuer: String,
    /// The account at the service, e.g. `alice@example.com`; may be empty.
    pub account: String,
    pub params: Params,
    /// Query parameters this reader does not use (Ente's `codeDisplay`, `image`, …), kept as
    /// they were so writing the entry back loses nothing.
    pub extra: Vec<(String, String)>,
}

/// Why a line is not a usable code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UriError {
    #[error("{}", t!("not an otpauth:// URI"))]
    NotOtpauth,
    #[error("{}", t!("unknown code type {kind} (expected totp, hotp or steam)", kind = format!("{:?}", .0)))]
    Kind(String),
    #[error("{}", t!("no secret"))]
    NoSecret,
    #[error("{}", t!("the secret is not base32"))]
    BadSecret,
    #[error("{}", t!("unsupported algorithm {algorithm}", algorithm = format!("{:?}", .0)))]
    Algorithm(String),
    #[error("{}", t!("bad {field}", field = .0))]
    Number(&'static str),
    #[error("{}", t!("not a Google Authenticator export: {why}", why = .0))]
    Migration(String),
}

impl Entry {
    /// The name shown in lists: `Issuer (account)`, or whichever of the two there is.
    pub fn label(&self) -> String {
        match (self.issuer.is_empty(), self.account.is_empty()) {
            (false, false) => format!("{} ({})", self.issuer, self.account),
            (false, true) => self.issuer.clone(),
            (true, false) => self.account.clone(),
            (true, true) => t!("(no name)"),
        }
    }

    /// The secret as base32, without padding: what a person types into another app.
    pub fn secret_base32(&self) -> Zeroizing<String> {
        Zeroizing::new(BASE32_NOPAD.encode(&self.params.secret))
    }

    /// Reads one URI. Leading and trailing spaces are ignored.
    pub fn parse(text: &str) -> Result<Self, UriError> {
        let text = Zeroizing::new(text.trim().replace('#', "%23"));
        let url = Url::parse(&text).map_err(|_| UriError::NotOtpauth)?;
        if url.scheme() != "otpauth" {
            return Err(UriError::NotOtpauth);
        }
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let label = percent_decode(url.path().trim_start_matches('/'));
        let mut issuer = None;
        let mut secret = None;
        let mut algorithm = None;
        let mut digits = None;
        let mut period = None;
        let mut counter = None;
        let mut extra = Vec::new();
        for (key, value) in url.query_pairs() {
            let value = value.into_owned();
            match key.to_ascii_lowercase().as_str() {
                "issuer" => issuer = Some(value),
                "secret" => secret = Some(Zeroizing::new(value)),
                "algorithm" => algorithm = Some(value),
                "digits" => digits = Some(value),
                "period" => period = Some(value),
                "counter" => counter = Some(value),
                _ => extra.push((key.into_owned(), value)),
            }
        }
        let (label_issuer, account) = match label.split_once(':') {
            Some((i, a)) => (Some(i.trim().to_string()), a.trim().to_string()),
            None => (None, label.trim().to_string()),
        };
        let issuer = issuer
            .map(|i| i.trim().to_string())
            .filter(|i| !i.is_empty())
            .or(label_issuer)
            .unwrap_or_default();
        let kind = match host.as_str() {
            "totp" if issuer.eq_ignore_ascii_case("steam") => Kind::Steam,
            "totp" => Kind::Totp,
            "hotp" => Kind::Hotp,
            "steam" => Kind::Steam,
            other => return Err(UriError::Kind(other.to_string())),
        };
        let secret = decode_secret(&secret.ok_or(UriError::NoSecret)?)?;
        let algorithm = match algorithm {
            Some(a) => Algorithm::parse(&a).ok_or(UriError::Algorithm(a))?,
            None => Algorithm::Sha1,
        };
        // An empty value is the default; `30.0` is 30.
        let number = |v: Option<String>, default: u64, what| match v.as_deref().map(str::trim) {
            None | Some("") => Ok(default),
            Some(v) => v
                .parse::<u64>()
                .ok()
                .or_else(|| {
                    v.parse::<f64>()
                        .ok()
                        .filter(|f| f.fract() == 0.0 && *f >= 0.0)
                        .map(|f| f as u64)
                })
                .ok_or(UriError::Number(what)),
        };
        let digits = number(digits, 6, "digits")?;
        if kind != Kind::Steam && !(1..=10).contains(&digits) {
            return Err(UriError::Number("digits"));
        }
        let period = number(period, 30, "period")?;
        if period == 0 {
            return Err(UriError::Number("period"));
        }
        let counter = number(counter, 0, "counter")?;
        Ok(Self {
            issuer,
            account,
            params: Params {
                kind,
                secret,
                algorithm,
                digits: digits as u32,
                period,
                counter,
            },
            extra,
        })
    }

    /// Writes the entry as a URI other apps (Ente included) read back to the same entry.
    pub fn to_uri(&self) -> Zeroizing<String> {
        let p = &self.params;
        let kind = match p.kind {
            Kind::Totp => "totp",
            Kind::Hotp => "hotp",
            Kind::Steam => "steam",
        };
        let label = if self.issuer.is_empty() {
            self.account.clone()
        } else {
            format!("{}:{}", self.issuer, self.account)
        };
        let mut url = Url::parse(&format!("otpauth://{kind}/")).expect("fixed URI parses");
        url.set_path(&label);
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("secret", &self.secret_base32());
            if !self.issuer.is_empty() {
                q.append_pair("issuer", &self.issuer);
            }
            q.append_pair("algorithm", p.algorithm.name());
            q.append_pair("digits", &p.digits.to_string());
            match p.kind {
                Kind::Hotp => {
                    q.append_pair("counter", &p.counter.to_string());
                }
                _ => {
                    q.append_pair("period", &p.period.to_string());
                }
            }
            for (k, v) in &self.extra {
                q.append_pair(k, v);
            }
        }
        Zeroizing::new(url.into())
    }
}

/// The entries of one pasted line: an `otpauth://` URI, or a Google Authenticator export
/// (`otpauth-migration://`), which may hold several.
pub fn parse_any(text: &str) -> Result<Vec<Entry>, UriError> {
    if text
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("otpauth-migration:")
    {
        crate::migration::parse(text)
    } else {
        Entry::parse(text).map(|e| vec![e])
    }
}

impl Entry {
    /// A time-based (TOTP, SHA1, 6 digits, 30 s) entry from a setup key as sites show it to type
    /// in by hand (`JBSW Y3DP EHPK 3PXP`), named `name` (`Issuer:account`, or just a name).
    /// `None` when the text is not a base32 key of at least 80 bits.
    pub fn from_setup_key(key: &str, name: &str) -> Option<Self> {
        let key = key.trim();
        if key.contains("://")
            || key
                .chars()
                .any(|c| !(c.is_ascii_alphanumeric() || " -=".contains(c)))
        {
            return None;
        }
        let secret = decode_secret(key).ok().filter(|s| s.len() >= 10)?;
        let (issuer, account) = match name.split_once(':') {
            Some((i, a)) => (i.trim().to_string(), a.trim().to_string()),
            None => (name.trim().to_string(), String::new()),
        };
        Some(Self {
            issuer,
            account,
            params: Params {
                kind: Kind::Totp,
                secret,
                algorithm: Algorithm::Sha1,
                digits: 6,
                period: 30,
                counter: 0,
            },
            extra: Vec::new(),
        })
    }

    /// Whether `text` looks like a setup key rather than a URI.
    pub fn is_setup_key(text: &str) -> bool {
        Self::from_setup_key(text, "").is_some()
    }
}

/// Base32 as people and apps write it: any case, spaces and dashes allowed, padding optional.
pub(crate) fn decode_secret(text: &str) -> Result<Zeroizing<Vec<u8>>, UriError> {
    let clean: Zeroizing<String> = Zeroizing::new(
        text.chars()
            .filter(|c| !matches!(c, ' ' | '-' | '='))
            .map(|c| c.to_ascii_uppercase())
            .collect(),
    );
    if clean.is_empty() {
        return Err(UriError::NoSecret);
    }
    // Some services hand out secrets whose last character carries stray low bits.
    let mut spec = BASE32_NOPAD.specification();
    spec.check_trailing_bits = false;
    let lenient = spec.encoding().expect("base32 specification is valid");
    lenient
        .decode(clean.as_bytes())
        .map(Zeroizing::new)
        .map_err(|_| UriError::BadSecret)
}

fn percent_decode(text: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", text.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// Reads a list of URIs, one per line (the plain export of Ente and others). Blank lines and
/// `#` comments are skipped; every other line gives an entry or an error with its line number.
pub fn parse_lines(text: &str) -> (Vec<Entry>, Vec<(usize, UriError)>) {
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match parse_any(line) {
            Ok(mut e) => entries.append(&mut e),
            Err(e) => errors.push((i + 1, e)),
        }
    }
    (entries, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_with_how_other_apps_write_numbers_and_algorithms() {
        let e = Entry::parse(
            "otpauth://totp/A:b?secret=JBSWY3DPEHPK3PXP&algorithm=SHA-256&digits=&period=30.0",
        )
        .unwrap();
        assert_eq!(e.params.algorithm, Algorithm::Sha256);
        assert_eq!((e.params.digits, e.params.period), (6, 30));
        assert_eq!(
            Entry::parse("otpauth://totp/A:b?secret=JBSWY3DPEHPK3PXP&period=1.5"),
            Err(UriError::Number("period"))
        );
    }

    #[test]
    fn a_setup_key_typed_by_hand_makes_a_time_code() {
        let e = Entry::from_setup_key(" jbsw y3dp ehpk 3pxp ", "GitHub:me").unwrap();
        assert_eq!((e.issuer.as_str(), e.account.as_str()), ("GitHub", "me"));
        assert_eq!(&*e.secret_base32(), "JBSWY3DPEHPK3PXP");
        assert_eq!(e.params.kind, Kind::Totp);
        assert!(Entry::is_setup_key("JBSW-Y3DP-EHPK-3PXP"));
        assert!(!Entry::is_setup_key("JBSW"), "too short");
        assert!(!Entry::is_setup_key(
            "otpauth://totp/x?secret=JBSWY3DPEHPK3PXP"
        ));
        assert!(!Entry::is_setup_key("hello world, not a key!"));
    }

    #[test]
    fn reads_a_google_style_uri() {
        let e = Entry::parse(
            "otpauth://totp/Example:alice@example.com?secret=JBSWY3DPEHPK3PXP&issuer=Example",
        )
        .unwrap();
        assert_eq!(e.issuer, "Example");
        assert_eq!(e.account, "alice@example.com");
        assert_eq!(e.params.kind, Kind::Totp);
        assert_eq!(e.params.digits, 6);
        assert_eq!(e.params.period, 30);
        assert_eq!(&*e.secret_base32(), "JBSWY3DPEHPK3PXP");
        assert_eq!(e.label(), "Example (alice@example.com)");
    }

    #[test]
    fn issuer_from_label_and_spaces_in_names() {
        let e =
            Entry::parse("otpauth://totp/My%20Bank:bob%20smith?secret=jbsw y3dp-ehpk3pxp").unwrap();
        assert_eq!(e.issuer, "My Bank");
        assert_eq!(e.account, "bob smith");
        assert_eq!(&*e.secret_base32(), "JBSWY3DPEHPK3PXP");
    }

    #[test]
    fn steam_by_host_or_issuer_and_hotp_counter() {
        let s = Entry::parse("otpauth://steam/Steam:carol?secret=JBSWY3DPEHPK3PXP").unwrap();
        assert_eq!(s.params.kind, Kind::Steam);
        let s = Entry::parse("otpauth://totp/x?secret=JBSWY3DPEHPK3PXP&issuer=steam").unwrap();
        assert_eq!(s.params.kind, Kind::Steam);
        let h = Entry::parse("otpauth://hotp/B:d?secret=JBSWY3DPEHPK3PXP&counter=7").unwrap();
        assert_eq!(h.params.kind, Kind::Hotp);
        assert_eq!(h.params.counter, 7);
    }

    #[test]
    fn errors_name_the_problem() {
        assert_eq!(Entry::parse("https://x"), Err(UriError::NotOtpauth));
        assert_eq!(Entry::parse("otpauth://totp/x"), Err(UriError::NoSecret));
        assert_eq!(
            Entry::parse("otpauth://totp/x?secret=1111"),
            Err(UriError::BadSecret)
        );
        assert_eq!(
            Entry::parse("otpauth://totp/x?secret=JBSWY3DP&algorithm=MD5"),
            Err(UriError::Algorithm("MD5".into()))
        );
        assert_eq!(
            Entry::parse("otpauth://totp/x?secret=JBSWY3DP&digits=0"),
            Err(UriError::Number("digits"))
        );
        assert_eq!(
            Entry::parse("otpauth://foo/x?secret=JBSWY3DP"),
            Err(UriError::Kind("foo".into()))
        );
    }

    #[test]
    fn writing_and_reading_back_keeps_everything() {
        let line = "otpauth://totp/GitHub:bob?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=GitHub&algorithm=Algorithm.sha256&digits=8&period=60&codeDisplay=%7B%22pinned%22%3Atrue%7D";
        let e = Entry::parse(line).unwrap();
        assert_eq!(e.params.algorithm, Algorithm::Sha256);
        assert_eq!(
            e.extra,
            vec![("codeDisplay".into(), "{\"pinned\":true}".into())]
        );
        let again = Entry::parse(&e.to_uri()).unwrap();
        assert_eq!(again, e);
        let h = Entry::parse("otpauth://hotp/Bank:dave?secret=JBSWY3DPEHPK3PXP&counter=5").unwrap();
        assert_eq!(Entry::parse(&h.to_uri()).unwrap(), h);
    }

    #[test]
    fn lines_skip_blanks_and_report_bad_ones() {
        let (entries, errors) =
            parse_lines("\n# comment\notpauth://totp/a?secret=JBSWY3DP\nnonsense\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(errors, vec![(4, UriError::NotOtpauth)]);
    }
}
