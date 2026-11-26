//! A small SQL tokenizer for the query editor: keywords, strings, numbers, comments, quoted
//! identifiers and operators. Everything else is plain text. It is deliberately not a parser; it
//! only has to colour a line correctly while the user types.

use std::ops::Range;

/// What a coloured run of SQL is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok {
    /// SELECT, FROM, WHERE and the rest of the reserved words.
    Keyword,
    /// `'text'`.
    Str,
    /// `12`, `3.5`, `1e9`.
    Number,
    /// `-- line` and `/* block */`.
    Comment,
    /// `"name"`, `` `name` `` and `[name]`.
    Quoted,
    /// `=`, `<>`, `||` and other operator characters.
    Operator,
}

/// A coloured run, as character indices into the text (not bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub kind: Tok,
}

const KEYWORDS: &[&str] = &[
    "ABORT",
    "ACTION",
    "ADD",
    "ALL",
    "ALTER",
    "ALWAYS",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT",
    "DATABASE",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "DETACH",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXCLUSIVE",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GENERATED",
    "GLOB",
    "GROUP",
    "HAVING",
    "IF",
    "IGNORE",
    "ILIKE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INDEXED",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INSTEAD",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATCH",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "NULLS",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OTHERS",
    "OUTER",
    "OVER",
    "PARTITION",
    "PLAN",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "QUERY",
    "RAISE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RESTRICT",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWID",
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TIES",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

/// True for a reserved word, in any letter case.
pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(word))
}

/// Colours of `text`, in order and without overlaps. Plain text has no span.
pub fn tokenize(text: &str) -> Vec<Span> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let at = |i: usize| chars.get(i).copied();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < n {
        let start = i;
        let c = chars[i];
        let kind = match c {
            '-' if at(i + 1) == Some('-') => {
                i = chars[i..]
                    .iter()
                    .position(|&ch| ch == '\n')
                    .map_or(n, |p| i + p);
                Some(Tok::Comment)
            }
            '/' if at(i + 1) == Some('*') => {
                i = block_comment_end(&chars, i);
                Some(Tok::Comment)
            }
            '\'' => {
                i = quoted_end(&chars, i, '\'');
                Some(Tok::Str)
            }
            '"' | '`' => {
                i = quoted_end(&chars, i, c);
                Some(Tok::Quoted)
            }
            '[' => {
                i = quoted_end(&chars, i, ']');
                Some(Tok::Quoted)
            }
            '0'..='9' => {
                i = number_end(&chars, i);
                Some(Tok::Number)
            }
            c if c.is_alphabetic() || c == '_' => {
                while i < n && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                is_keyword(&word).then_some(Tok::Keyword)
            }
            '=' | '<' | '>' | '!' | '+' | '-' | '*' | '/' | '%' | '|' | '&' | '^' | '~' => {
                while i < n && "=<>!+-*/%|&^~".contains(chars[i]) {
                    if chars[i] == '-' && at(i + 1) == Some('-')
                        || chars[i] == '/' && at(i + 1) == Some('*')
                    {
                        break;
                    }
                    i += 1;
                }
                if i == start {
                    i += 1;
                }
                Some(Tok::Operator)
            }
            _ => {
                i += 1;
                None
            }
        };
        if let Some(kind) = kind {
            spans.push(Span {
                range: start..i,
                kind,
            });
        }
    }
    spans
}

/// Index just past the closing quote that matches the one at `start`. Doubled quotes escape
/// themselves (`'it''s'`). An unterminated string runs to the end.
fn quoted_end(chars: &[char], start: usize, close: char) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == close {
            if close != ']' && chars.get(i + 1) == Some(&close) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    chars.len()
}

fn block_comment_end(chars: &[char], start: usize) -> usize {
    let mut i = start + 2;
    while i + 1 < chars.len() {
        if chars[i] == '*' && chars[i + 1] == '/' {
            return i + 2;
        }
        i += 1;
    }
    chars.len()
}

fn number_end(chars: &[char], start: usize) -> usize {
    let mut i = start;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if chars.get(i) == Some(&'.') {
        i += 1;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
    }
    if matches!(chars.get(i), Some('e' | 'E')) {
        let mut j = i + 1;
        if matches!(chars.get(j), Some('+' | '-')) {
            j += 1;
        }
        if chars.get(j).is_some_and(char::is_ascii_digit) {
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(String, Tok)> {
        let chars: Vec<char> = text.chars().collect();
        tokenize(text)
            .into_iter()
            .map(|s| (chars[s.range].iter().collect(), s.kind))
            .collect()
    }

    #[test]
    fn keywords_in_any_case_are_coloured_and_names_are_not() {
        let got = kinds("select name from users");
        assert_eq!(
            got,
            vec![
                ("select".to_string(), Tok::Keyword),
                ("from".to_string(), Tok::Keyword),
            ]
        );
    }

    #[test]
    fn strings_numbers_comments_identifiers_and_operators() {
        let got = kinds("SELECT 'it''s', 12.5e3 -- note\n\"id\" <> 3 /* c */ [a b]");
        let want = vec![
            ("SELECT".to_string(), Tok::Keyword),
            ("'it''s'".to_string(), Tok::Str),
            ("12.5e3".to_string(), Tok::Number),
            ("-- note".to_string(), Tok::Comment),
            ("\"id\"".to_string(), Tok::Quoted),
            ("<>".to_string(), Tok::Operator),
            ("3".to_string(), Tok::Number),
            ("/* c */".to_string(), Tok::Comment),
            ("[a b]".to_string(), Tok::Quoted),
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn unterminated_string_runs_to_the_end() {
        assert_eq!(kinds("x 'open"), vec![("'open".to_string(), Tok::Str)]);
    }

    #[test]
    fn word_with_digits_is_not_a_number() {
        assert!(kinds("t1 x2").is_empty());
    }
}
