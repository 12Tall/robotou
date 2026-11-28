//! The name in an SQLite error message that the editor underlines: `no such column: x` gives `x`,
//! `near "x": syntax error` gives `x`.

/// The token an error message points at, or `None` when the message names none.
pub fn error_token(message: &str) -> Option<String> {
    const PREFIXES: [&str; 6] = [
        "no such column: ",
        "no such table: ",
        "no such function: ",
        "ambiguous column name: ",
        "no such index: ",
        "no such view: ",
    ];
    for prefix in PREFIXES {
        if let Some(rest) = message.strip_prefix(prefix) {
            // The Db layer appends " in <statement> at offset N", so the name ends at a space.
            let name = rest
                .trim()
                .split([' ', ';', ',', ')'])
                .next()
                .unwrap_or_default();
            let token = name.rsplit('.').next().unwrap_or(name);
            return (!token.is_empty()).then(|| token.to_string());
        }
    }
    if let Some(rest) = message.strip_prefix("near \"") {
        let token = rest.split('"').next().unwrap_or_default();
        return (!token.is_empty()).then(|| token.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_taken_from_sqlite_messages() {
        assert_eq!(error_token("no such column: x"), Some("x".into()));
        assert_eq!(error_token("no such column: i.titel"), Some("titel".into()));
        assert_eq!(
            error_token("near \"frm\": syntax error"),
            Some("frm".into())
        );
        assert_eq!(error_token("near \"\": syntax error"), None);
        assert_eq!(error_token("UNIQUE constraint failed: users.name"), None);
    }
}
