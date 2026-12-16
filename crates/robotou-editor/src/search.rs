//! Find and replace over a text. A query is a literal string or a regular expression; matching is
//! case-insensitive unless the query has an uppercase char ("smart case"). Works on bytes; the
//! caller converts to char indices for the buffer.

use std::ops::Range;

use regex::{Regex, RegexBuilder};

/// A compiled query.
pub struct Matcher {
    regex: Regex,
    /// True for regex queries: replacements expand `$1`-style groups.
    regex_mode: bool,
}

impl Matcher {
    /// Compiles `query`. `Ok(None)` for an empty query. An invalid regex gives its message.
    pub fn new(query: &str, regex_mode: bool) -> Result<Option<Matcher>, String> {
        if query.is_empty() {
            return Ok(None);
        }
        let pattern = if regex_mode {
            query.to_string()
        } else {
            regex::escape(query)
        };
        // Smart case: a query with no uppercase char matches any case.
        let ignore_case = !query.chars().any(char::is_uppercase);
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|err| error_reason(&err.to_string()))?;
        Ok(Some(Matcher { regex, regex_mode }))
    }

    /// Byte ranges of all non-empty matches, in order and without overlap.
    pub fn find(&self, text: &str) -> Vec<Range<usize>> {
        self.regex
            .find_iter(text)
            .filter(|m| !m.is_empty())
            .map(|m| m.range())
            .collect()
    }

    /// The replacement for every match: byte range and new text. In regex mode `$1` and
    /// `${name}` in `replacement` expand to the groups; otherwise it is inserted as typed.
    pub fn replacements(&self, text: &str, replacement: &str) -> Vec<(Range<usize>, String)> {
        let mut out = Vec::new();
        for caps in self.regex.captures_iter(text) {
            let Some(whole) = caps.get(0) else {
                continue;
            };
            if whole.is_empty() {
                continue;
            }
            let new = if self.regex_mode {
                let mut expanded = String::new();
                caps.expand(replacement, &mut expanded);
                expanded
            } else {
                replacement.to_string()
            };
            out.push((whole.range(), new));
        }
        out
    }
}

/// Regex syntax errors start with a generic heading; the diagnosis follows the pattern.
fn error_reason(message: &str) -> String {
    let reason = message.lines().next_back().unwrap_or(message).trim();
    reason.strip_prefix("error: ").unwrap_or(reason).to_string()
}

/// Converts byte ranges to char ranges, given a function from byte offset to char index.
pub fn to_char_ranges(
    ranges: Vec<Range<usize>>,
    byte_to_char: impl Fn(usize) -> usize,
) -> Vec<Range<usize>> {
    ranges
        .into_iter()
        .map(|r| byte_to_char(r.start)..byte_to_char(r.end))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, query: &str, regex: bool) -> Vec<String> {
        let matcher = Matcher::new(query, regex).unwrap().unwrap();
        matcher
            .find(text)
            .into_iter()
            .map(|r| text[r].to_string())
            .collect()
    }

    #[test]
    fn empty_query_has_no_matcher() {
        assert!(Matcher::new("", false).unwrap().is_none());
    }

    #[test]
    fn lowercase_query_ignores_case() {
        assert_eq!(found("Foo foo FOO", "foo", false), ["Foo", "foo", "FOO"]);
    }

    #[test]
    fn query_with_capitals_is_case_sensitive() {
        assert_eq!(found("Foo foo FOO", "Foo", false), ["Foo"]);
        assert_eq!(
            found("Foo foo", "Foo", true),
            ["Foo"],
            "smart case in regex mode too"
        );
    }

    #[test]
    fn literal_mode_escapes_metacharacters() {
        assert_eq!(found("a.b axb a+b", "a.b", false), ["a.b"]);
        assert_eq!(found("x(1) x(2)", "x(2)", false), ["x(2)"]);
    }

    #[test]
    fn regex_mode_matches_patterns() {
        assert_eq!(found("id=12 id=345", r"id=\d+", true), ["id=12", "id=345"]);
    }

    #[test]
    fn invalid_regex_is_an_error_with_one_line() {
        let err = Matcher::new("(unclosed", true).err().expect("error");
        assert!(err.contains("unclosed group"), "{err}");
        assert!(!err.contains('\n'));
    }

    #[test]
    fn empty_matches_are_skipped() {
        assert!(found("abc", "x*", true).is_empty());
    }

    #[test]
    fn replacements_expand_groups_only_in_regex_mode() {
        let text = "cat dog";
        let regex = Matcher::new(r"(\w+)", true).unwrap().unwrap();
        let out = regex.replacements(text, "<$1>");
        assert_eq!(out[0], (0..3, "<cat>".to_string()));
        let literal = Matcher::new("(", false).unwrap().unwrap();
        let out = literal.replacements("a(b", "$1");
        assert_eq!(out, vec![(1..2, "$1".to_string())]);
    }

    #[test]
    fn byte_ranges_convert_to_char_ranges() {
        let text = "é=1 é=2";
        let matcher = Matcher::new("é=", false).unwrap().unwrap();
        let bytes = matcher.find(text);
        let chars: Vec<char> = text.chars().collect();
        let converted = to_char_ranges(bytes, |b| text[..b].chars().count());
        assert_eq!(converted, vec![0..2, 4..6]);
        assert_eq!(chars[0], 'é');
    }
}
