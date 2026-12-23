//! `otpauth://` URIs, as Google Authenticator, Ente Auth and most other apps write them:
//! `otpauth://totp/Issuer:account?secret=BASE32&issuer=Issuer&algorithm=SHA1&digits=6&period=30`.
//! `otpauth://hotp/…&counter=N` and Ente's `otpauth://steam/…` are read too.

use std::collections::HashSet;

use data_encoding::BASE32_NOPAD;
use robotou_core::t;
use url::Url;
use zeroize::Zeroizing;

use crate::otp::{Algorithm, Kind, Params};

/// Canonical query parameter key used by Ente Auth for display metadata (`note`, `tags`, `pinned`, …).
const CODE_DISPLAY_KEY: &str = "codeDisplay";

/// Normalizes a list of tags by trimming whitespace, dropping empty strings, and deduplicating
/// case-insensitively while preserving the first occurrence's casing and deterministic order.
pub fn normalize_tags<I, S>(tags: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in tags {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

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

    fn code_display_map(&self) -> Option<serde_json::Map<String, serde_json::Value>> {
        let (_, raw) = self
            .extra
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(CODE_DISPLAY_KEY))?;
        match serde_json::from_str::<serde_json::Value>(raw).ok()? {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        }
    }

    fn update_code_display(
        &mut self,
        mutate: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) {
        let first_idx = self
            .extra
            .iter()
            .position(|(k, _)| k.eq_ignore_ascii_case(CODE_DISPLAY_KEY));
        let mut map = first_idx
            .and_then(|idx| serde_json::from_str::<serde_json::Value>(&self.extra[idx].1).ok())
            .and_then(|v| match v {
                serde_json::Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        mutate(&mut map);
        if map.is_empty() {
            self.extra
                .retain(|(k, _)| !k.eq_ignore_ascii_case(CODE_DISPLAY_KEY));
            return;
        }
        let encoded =
            serde_json::to_string(&serde_json::Value::Object(map)).expect("JSON map serializes");
        match first_idx {
            Some(idx) => {
                self.extra[idx] = (CODE_DISPLAY_KEY.to_string(), encoded);
                let mut i = idx + 1;
                while i < self.extra.len() {
                    if self.extra[i].0.eq_ignore_ascii_case(CODE_DISPLAY_KEY) {
                        self.extra.remove(i);
                    } else {
                        i += 1;
                    }
                }
            }
            None => self.extra.push((CODE_DISPLAY_KEY.to_string(), encoded)),
        }
    }

    /// Whether this entry has a non-empty note in Ente's `codeDisplay` JSON.
    pub fn has_note(&self) -> bool {
        self.code_display_map()
            .as_ref()
            .and_then(|m| m.get("note"))
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Reads the optional note from Ente's `codeDisplay` JSON (case-insensitive query key).
    /// Returns `None` if absent or whitespace-only.
    pub fn note(&self) -> Option<Zeroizing<String>> {
        let map = self.code_display_map()?;
        let s = map.get("note")?.as_str()?;
        if s.trim().is_empty() {
            None
        } else {
            Some(Zeroizing::new(s.to_string()))
        }
    }

    /// Sets or clears `codeDisplay.note` (using canonical `"codeDisplay"` key).
    /// Empty or whitespace-only notes clear the field. Unknown `codeDisplay` fields are preserved;
    /// if `codeDisplay` becomes an empty object `{}`, the query parameter is removed.
    pub fn set_note(&mut self, note: Option<&str>) {
        let cleaned = note.map(str::trim).filter(|s| !s.is_empty());
        if cleaned.is_none() && self.code_display_map().is_none() {
            return;
        }
        self.update_code_display(|map| match cleaned {
            Some(text) => {
                map.insert(
                    "note".to_string(),
                    serde_json::Value::String(text.to_string()),
                );
            }
            None => {
                map.remove("note");
            }
        });
    }

    /// Reads normalized tags from Ente's `codeDisplay.tags` (case-insensitive query key).
    /// Tags are trimmed, non-empty, and deduplicated case-insensitively in first-seen order.
    pub fn tags(&self) -> Vec<String> {
        let Some(map) = self.code_display_map() else {
            return Vec::new();
        };
        let Some(arr) = map.get("tags").and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        normalize_tags(arr.iter().filter_map(|v| v.as_str()))
    }

    /// Display overrides belong to encrypted entry metadata, never the group name.
    pub fn group_badges(&self) -> Vec<(String, String)> {
        self.code_display_map()
            .and_then(|mut m| m.remove("robotouGroupBadges"))
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub fn set_group_badge(&mut self, group: &str, value: &str) {
        let key = group.to_lowercase();
        let mut items = self.group_badges();
        items.retain(|(name, _)| name != &key);
        if !value.is_empty() {
            items.push((key, value.to_string()));
        }
        self.update_code_display(|map| {
            if items.is_empty() {
                map.remove("robotouGroupBadges");
            } else {
                map.insert("robotouGroupBadges".into(), serde_json::json!(items));
            }
        });
    }

    /// Sets `codeDisplay.tags` after normalization (trimmed, non-empty, case-insensitively
    /// deduplicated in first-seen order), using canonical `"codeDisplay"` key.
    /// An empty list clears the `tags` field. Unknown `codeDisplay` fields are preserved;
    /// if `codeDisplay` becomes an empty object `{}`, the query parameter is removed.
    pub fn set_tags<I, S>(&mut self, tags: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let normalized = normalize_tags(tags);
        for (name, _) in self.group_badges() {
            if !normalized.iter().any(|t| t.to_lowercase() == name) {
                self.set_group_badge(&name, "");
            }
        }
        if normalized.is_empty() && self.code_display_map().is_none() {
            return;
        }
        self.update_code_display(|map| {
            if normalized.is_empty() {
                map.remove("tags");
            } else {
                map.insert(
                    "tags".to_string(),
                    serde_json::Value::Array(
                        normalized
                            .into_iter()
                            .map(serde_json::Value::String)
                            .collect(),
                    ),
                );
            }
        });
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

    #[test]
    fn codedisplay_note_tags_and_unknown_fields_round_trip() {
        let uri = "otpauth://totp/GitHub:alice?secret=JBSWY3DPEHPK3PXP&issuer=GitHub&codedisplay=%7B%22pinned%22%3Atrue%2C%22trashed%22%3Afalse%2C%22icon%22%3A%22gh%22%2C%22note%22%3A%22backup%20codes%22%2C%22tags%22%3A%5B%22%20Work%20%22%2C%22cloud%22%2C%22work%22%2C%22%22%5D%7D";
        let mut e = Entry::parse(uri).unwrap();
        assert!(e.has_note());
        assert_eq!(
            e.note().as_deref().map(String::as_str),
            Some("backup codes")
        );
        assert_eq!(e.tags(), vec!["Work".to_string(), "cloud".to_string()]);

        // Updating note preserves unknown fields and canonicalizes query key to "codeDisplay".
        e.set_note(Some("  new recovery #1 + & = %  \nline2  "));
        assert!(e.extra.iter().any(|(k, _)| k == "codeDisplay"));
        assert!(!e.extra.iter().any(|(k, _)| k == "codedisplay"));

        let round = Entry::parse(&e.to_uri()).unwrap();
        assert_eq!(round, e);
        assert_eq!(
            round.note().as_deref().map(String::as_str),
            Some("new recovery #1 + & = %  \nline2")
        );
        assert_eq!(round.tags(), vec!["Work".to_string(), "cloud".to_string()]);
        let raw = round
            .extra
            .iter()
            .find(|(k, _)| k == "codeDisplay")
            .map(|(_, v)| v.as_str())
            .unwrap();
        let obj: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(obj["pinned"], serde_json::Value::Bool(true));
        assert_eq!(obj["trashed"], serde_json::Value::Bool(false));
        assert_eq!(obj["icon"], serde_json::Value::String("gh".into()));

        // Clearing note & tags still preserves unknown fields.
        e.set_note(Some("   \t  "));
        e.set_tags::<_, &str>([]);
        assert!(!e.has_note());
        assert!(e.note().is_none());
        assert!(e.tags().is_empty());
        let raw = e
            .extra
            .iter()
            .find(|(k, _)| k == "codeDisplay")
            .map(|(_, v)| v.as_str())
            .unwrap();
        let obj: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert!(obj.get("note").is_none());
        assert!(obj.get("tags").is_none());
        assert_eq!(obj["pinned"], serde_json::Value::Bool(true));
    }

    #[test]
    fn clearing_note_and_tags_removes_empty_codedisplay() {
        let mut e = Entry::parse("otpauth://totp/Ex:me?secret=JBSWY3DPEHPK3PXP").unwrap();
        assert!(e.extra.is_empty());
        // Clearing when absent is a no-op.
        e.set_note(None);
        e.set_tags::<_, &str>([]);
        assert!(e.extra.is_empty());

        e.set_note(Some("secret note"));
        e.set_tags(["Dev", "ops"]);
        assert_eq!(e.extra.len(), 1);
        assert_eq!(e.extra[0].0, "codeDisplay");

        e.set_note(None);
        assert_eq!(e.extra.len(), 1);
        assert_eq!(e.tags(), vec!["Dev".to_string(), "ops".to_string()]);

        e.set_tags(["   ", ""]);
        assert!(
            e.extra.is_empty(),
            "empty codeDisplay object is removed cleanly: {:?}",
            e.extra
        );
        let again = Entry::parse(&e.to_uri()).unwrap();
        assert!(again.extra.is_empty());
    }

    #[test]
    fn tag_normalization_trims_drops_empty_and_deduplicates_case_insensitively() {
        assert_eq!(
            normalize_tags(["  Work ", "", "   ", "Cloud", "work", "CLOUD", "中文", "dev"]),
            vec![
                "Work".to_string(),
                "Cloud".to_string(),
                "中文".to_string(),
                "dev".to_string()
            ]
        );
    }

    #[test]
    fn malformed_codedisplay_is_ignored_safely_on_read() {
        let e = Entry::parse("otpauth://totp/Ex:me?secret=JBSWY3DPEHPK3PXP&codeDisplay=not-json")
            .unwrap();
        assert!(!e.has_note());
        assert!(e.note().is_none());
        assert!(e.tags().is_empty());
    }
}
