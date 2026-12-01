//! Where in a statement an error is: the place SQLite reported, else the name its message
//! gives (`no such table: t`), found in the statement. Ported from draft PR #8
//! (`pane/errors.rs`), which used only the message.

use std::ops::Range;

/// Messages that end in the name they are about.
const NAMED: [&str; 6] = [
    "no such column: ",
    "no such table: ",
    "no such function: ",
    "ambiguous column name: ",
    "no such index: ",
    "no such view: ",
];

/// The byte range in `sql` to mark for `message`: the token at `offset` when SQLite gave one,
/// else the first whole-word use of the name the message gives, outside strings and comments.
/// `None` when neither is found.
pub fn place(sql: &str, message: &str, offset: Option<usize>) -> Option<Range<usize>> {
    if let Some(at) = offset.filter(|&at| at <= sql.len() && sql.is_char_boundary(at)) {
        return Some(at..token_end(sql, at));
    }
    let name = NAMED
        .iter()
        .find_map(|prefix| message.strip_prefix(prefix))?;
    // `main.t`, `i.titel`: the last part is what is missing.
    let name = name.trim().rsplit('.').next()?;
    let name = name.trim_matches(['"', '`', '[', ']']);
    if name.is_empty() {
        return None;
    }
    find_word(sql, name).map(|at| at..at + name.len())
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The end of the token that starts at `at`: a quoted name or string, a word, or one character.
fn token_end(sql: &str, at: usize) -> usize {
    let rest = &sql[at..];
    let mut chars = rest.char_indices();
    let Some((_, first)) = chars.next() else {
        return at;
    };
    let close = match first {
        '\'' | '"' | '`' => Some(first),
        '[' => Some(']'),
        _ => None,
    };
    if let Some(close) = close {
        return chars
            .find(|&(_, c)| c == close)
            .map_or(sql.len(), |(i, c)| at + i + c.len_utf8());
    }
    if !is_word(first) {
        return at + first.len_utf8();
    }
    rest.char_indices()
        .find(|&(_, c)| !is_word(c))
        .map_or(sql.len(), |(i, _)| at + i)
}

/// The first use of `name` as a whole word (or quoted name), ignoring case, outside strings and
/// comments.
fn find_word(sql: &str, name: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &sql[i..];
        if rest.starts_with("--") {
            i += rest.find('\n').unwrap_or(rest.len());
        } else if let Some(body) = rest.strip_prefix("/*") {
            i += body.find("*/").map_or(rest.len(), |n| n + 4);
        } else if rest.starts_with('\'') {
            i = token_end(sql, i);
        } else if rest.starts_with(['"', '`', '[']) {
            let end = token_end(sql, i);
            let inner = &sql[i + 1..end.saturating_sub(1).max(i + 1)];
            if inner.eq_ignore_ascii_case(name) {
                return Some(i + 1);
            }
            i = end;
        } else {
            let c = rest.chars().next()?;
            if is_word(c) {
                let end = token_end(sql, i);
                if sql[i..end].eq_ignore_ascii_case(name) {
                    return Some(i);
                }
                i = end;
            } else {
                i += c.len_utf8();
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked<'a>(sql: &'a str, message: &str, offset: Option<usize>) -> Option<&'a str> {
        place(sql, message, offset).map(|r| &sql[r])
    }

    #[test]
    fn sqlite_s_place_is_the_token_there() {
        let sql = "SELECT nope, 'x' FROM t";
        assert_eq!(marked(sql, "no such column: nope", Some(7)), Some("nope"));
        assert_eq!(marked(sql, "", Some(13)), Some("'x'"));
        assert_eq!(marked("SELECT 1 FRM x", "", Some(9)), Some("FRM"));
        assert_eq!(marked("SELECT \"a b\" x", "", Some(7)), Some("\"a b\""));
        assert_eq!(marked("SELECT (", "", Some(8)), Some(""), "at the end");
        assert_eq!(marked("SELECT 1 +", "", Some(9)), Some("+"));
        assert_eq!(marked("SELECT é", "", Some(8)), None, "not a char boundary");
    }

    #[test]
    fn a_named_place_is_found_as_a_whole_word_outside_strings() {
        let sql = "SELECT 'missing', x -- missing\nFROM missing_too, Missing";
        assert_eq!(
            place(sql, "no such table: missing", None),
            Some(49..56),
            "{:?}",
            &sql[49..56]
        );
        assert_eq!(
            marked("SELECT i.titel FROM t i", "no such column: i.titel", None),
            Some("titel")
        );
        assert_eq!(
            marked("SELECT * FROM \"my t\"", "no such table: main.my t", None),
            Some("my t")
        );
        assert_eq!(marked("SELECT 1", "no such table: x", None), None);
        assert_eq!(
            marked("SELECT 1", "UNIQUE constraint failed: t.x", None),
            None
        );
    }
}
