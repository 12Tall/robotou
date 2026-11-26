//! A single SQL cell value and its renderings: grid text, SQL literals, CSV and JSON.

use std::cmp::Ordering;
use std::fmt::Write as _;

use crate::db::Dialect;

/// Bytes of a blob shown in the grid before it is cut with `…`.
pub const BLOB_PREVIEW_BYTES: usize = 8;

/// One cell.
#[derive(Debug, Clone)]
pub enum Value {
    /// SQL NULL.
    Null,
    /// 64-bit integer.
    Integer(i64),
    /// 64-bit float.
    Real(f64),
    /// UTF-8 text.
    Text(String),
    /// Raw bytes.
    Blob(Vec<u8>),
}

impl Value {
    /// Whether this is SQL NULL.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Text shown in the grid and in Markdown: `NULL`, numbers, text as is, blobs as
    /// `x'0a1b2c3d…' (42 B)`.
    pub fn display(&self) -> String {
        match self {
            Value::Null => "NULL".to_string(),
            Value::Integer(i) => i.to_string(),
            Value::Real(f) => format_real(*f),
            Value::Text(s) => s.clone(),
            Value::Blob(bytes) => {
                let shown = &bytes[..bytes.len().min(BLOB_PREVIEW_BYTES)];
                let mut out = format!("x'{}", hex(shown));
                if bytes.len() > BLOB_PREVIEW_BYTES {
                    out.push('…');
                }
                out.push('\'');
                if bytes.len() > BLOB_PREVIEW_BYTES {
                    let _ = write!(out, " ({} B)", bytes.len());
                }
                out
            }
        }
    }

    /// A literal that reads back as the same value in `dialect`. Strings are quoted with `''`
    /// escaping, blobs use `X'..'`, reals round-trip. NaN has no SQL form (SQLite stores it as
    /// NULL), infinities become `9e999` / `-9e999`.
    pub fn to_sql_literal(&self, dialect: Dialect) -> String {
        match dialect {
            Dialect::Sqlite => match self {
                Value::Null => "NULL".to_string(),
                Value::Integer(i) => i.to_string(),
                Value::Real(f) if f.is_nan() => "NULL".to_string(),
                Value::Real(f) if f.is_infinite() => {
                    if *f > 0.0 { "9e999" } else { "-9e999" }.to_string()
                }
                Value::Real(f) => format_real(*f),
                Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
                Value::Blob(bytes) => format!("X'{}'", hex(bytes)),
            },
        }
    }

    /// One RFC 4180 field: NULL is empty, blobs are written in full as `x'..'`, and a field is
    /// quoted only when it holds a comma, a quote or a line break.
    pub fn to_csv_field(&self) -> String {
        let raw = match self {
            Value::Null => return String::new(),
            Value::Text(s) => s.clone(),
            Value::Blob(bytes) => format!("x'{}'", hex(bytes)),
            other => other.display(),
        };
        if raw.contains([',', '"', '\r', '\n']) {
            format!("\"{}\"", raw.replace('"', "\"\""))
        } else {
            raw
        }
    }

    /// JSON form: numbers stay numbers (non-finite reals become null), blobs become a hex string.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Null => serde_json::Value::Null,
            Value::Integer(i) => serde_json::Value::from(*i),
            Value::Real(f) => serde_json::Number::from_f64(*f)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            Value::Text(s) => serde_json::Value::String(s.clone()),
            Value::Blob(bytes) => serde_json::Value::String(format!("x'{}'", hex(bytes))),
        }
    }

    /// The inverse of [`Value::to_json`] for imported data: whole numbers become integers,
    /// other numbers reals, arrays and objects are stored as their JSON text.
    pub fn from_json(value: &serde_json::Value) -> Value {
        match value {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Integer(i64::from(*b)),
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(i) => Value::Integer(i),
                None => Value::Real(n.as_f64().unwrap_or(f64::NAN)),
            },
            serde_json::Value::String(s) => Value::Text(s.clone()),
            other => Value::Text(other.to_string()),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Value::Null => 0,
            Value::Integer(_) => 1,
            Value::Real(_) => 2,
            Value::Text(_) => 3,
            Value::Blob(_) => 4,
        }
    }
}

/// A total order (NULL < numbers < text < blobs, reals by `total_cmp`) so values can be
/// keys of ordered collections. Consistent with `Eq`.
impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
            (Value::Real(a), Value::Real(b)) => a.total_cmp(b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Value {}

/// Shortest text that reads back as the same float.
fn format_real(f: f64) -> String {
    if f.is_nan() {
        "NaN".to_string()
    } else if f.is_infinite() {
        if f > 0.0 { "Inf" } else { "-Inf" }.to_string()
    } else {
        format!("{f:?}")
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_forms() {
        assert_eq!(Value::Null.display(), "NULL");
        assert_eq!(Value::Integer(-4).display(), "-4");
        assert_eq!(Value::Real(2.0).display(), "2.0");
        assert_eq!(Value::Text("a'b".into()).display(), "a'b");
        assert_eq!(Value::Blob(vec![0x0a, 0x1b]).display(), "x'0a1b'");
        let long = Value::Blob((0u8..20).collect());
        assert_eq!(long.display(), "x'0001020304050607…' (20 B)");
    }

    #[test]
    fn sql_literals() {
        let d = Dialect::Sqlite;
        assert_eq!(Value::Null.to_sql_literal(d), "NULL");
        assert_eq!(Value::Text("it's".into()).to_sql_literal(d), "'it''s'");
        assert_eq!(Value::Blob(vec![1, 255]).to_sql_literal(d), "X'01ff'");
        assert_eq!(Value::Blob(vec![]).to_sql_literal(d), "X''");
        assert_eq!(Value::Real(f64::NAN).to_sql_literal(d), "NULL");
        assert_eq!(Value::Real(f64::INFINITY).to_sql_literal(d), "9e999");
        assert_eq!(Value::Real(f64::NEG_INFINITY).to_sql_literal(d), "-9e999");
        let x = 0.1_f64 + 0.2;
        let back: f64 = Value::Real(x).to_sql_literal(d).parse().unwrap();
        assert_eq!(back, x);
    }

    #[test]
    fn csv_fields() {
        assert_eq!(Value::Null.to_csv_field(), "");
        assert_eq!(Value::Text("plain".into()).to_csv_field(), "plain");
        assert_eq!(Value::Text("a,b".into()).to_csv_field(), "\"a,b\"");
        assert_eq!(
            Value::Text("say \"hi\"".into()).to_csv_field(),
            "\"say \"\"hi\"\"\""
        );
        assert_eq!(
            Value::Text("two\nlines".into()).to_csv_field(),
            "\"two\nlines\""
        );
        assert_eq!(Value::Integer(7).to_csv_field(), "7");
        assert_eq!(
            Value::Blob((0u8..12).collect()).to_csv_field(),
            "x'000102030405060708090a0b'"
        );
    }

    #[test]
    fn json_round_trip() {
        assert_eq!(Value::Null.to_json(), serde_json::Value::Null);
        assert_eq!(Value::Integer(3).to_json(), serde_json::json!(3));
        assert_eq!(Value::Real(f64::NAN).to_json(), serde_json::Value::Null);
        assert_eq!(Value::from_json(&serde_json::json!(3)), Value::Integer(3));
        assert_eq!(Value::from_json(&serde_json::json!(2.5)), Value::Real(2.5));
        assert_eq!(
            Value::from_json(&serde_json::json!(true)),
            Value::Integer(1)
        );
        assert_eq!(
            Value::from_json(&serde_json::json!([1, 2])),
            Value::Text("[1,2]".into())
        );
    }

    #[test]
    fn ordering_is_total_and_consistent_with_eq() {
        assert!(Value::Null < Value::Integer(0));
        assert!(Value::Integer(9) < Value::Real(0.0));
        assert!(Value::Real(f64::NAN) == Value::Real(f64::NAN));
        assert!(Value::Real(-0.0) != Value::Real(0.0));
        assert!(Value::Text("a".into()) < Value::Blob(vec![]));
    }
}
