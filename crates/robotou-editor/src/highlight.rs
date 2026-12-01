//! Syntax highlighting. Tree-sitter grammars produce byte ranges with a capture name; the diff
//! pseudo-language is line based and needs no grammar. Nothing here touches the screen.

use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;

use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

/// Files at or above this size are not highlighted.
pub const MAX_HIGHLIGHT_BYTES: usize = 1024 * 1024;

/// Capture names the grammars are configured with. A capture such as `function.method` maps to
/// the longest recognised prefix, so only names listed here ever come back from [`highlight`].
const CAPTURE_NAMES: &[&str] = &[
    "attribute",
    "comment",
    "constant",
    "constant.builtin",
    "constructor",
    "embedded",
    "escape",
    "function",
    "function.macro",
    "keyword",
    "module",
    "number",
    "operator",
    "property",
    "punctuation",
    "string",
    "tag",
    "text",
    "text.emphasis",
    "text.literal",
    "text.reference",
    "text.strong",
    "text.title",
    "text.uri",
    "type",
    "variable",
];

/// A language a buffer can be highlighted as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Rust,
    Python,
    Json,
    Toml,
    Bash,
    Markdown,
    /// Unified diff text, highlighted line by line.
    Diff,
    /// SQL (SQLite's dialect), highlighted by a small lexer: no grammar is bundled.
    Sql,
}

impl Language {
    /// The language for a file name, judged by its extension.
    pub fn from_path(path: &Path) -> Option<Language> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Language::from_extension(&ext)
    }

    /// The language for a bare extension such as `rs`.
    pub fn from_extension(ext: &str) -> Option<Language> {
        match ext {
            "rs" => Some(Language::Rust),
            "py" => Some(Language::Python),
            "json" => Some(Language::Json),
            "toml" => Some(Language::Toml),
            "sh" | "bash" => Some(Language::Bash),
            "md" | "markdown" => Some(Language::Markdown),
            "diff" | "patch" => Some(Language::Diff),
            "sql" => Some(Language::Sql),
            _ => None,
        }
    }

    /// Short lower-case name, for the status line and tests.
    pub fn name(self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::Python => "python",
            Language::Json => "json",
            Language::Toml => "toml",
            Language::Bash => "bash",
            Language::Markdown => "markdown",
            Language::Diff => "diff",
            Language::Sql => "sql",
        }
    }
}

/// Highlight spans: a byte range of the text and the capture name that colours it. Spans are
/// sorted by start and do not overlap.
pub type Span = (Range<usize>, &'static str);

static RUST: OnceLock<HighlightConfiguration> = OnceLock::new();
static PYTHON: OnceLock<HighlightConfiguration> = OnceLock::new();
static JSON: OnceLock<HighlightConfiguration> = OnceLock::new();
static TOML: OnceLock<HighlightConfiguration> = OnceLock::new();
static BASH: OnceLock<HighlightConfiguration> = OnceLock::new();
static MARKDOWN: OnceLock<HighlightConfiguration> = OnceLock::new();

/// The compiled configuration of a tree-sitter language, built on first use.
/// Diff has no grammar and returns `None`.
fn config(lang: Language) -> Option<&'static HighlightConfiguration> {
    let (cell, name, grammar, query) = match lang {
        Language::Rust => (
            &RUST,
            "rust",
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::HIGHLIGHTS_QUERY,
        ),
        Language::Python => (
            &PYTHON,
            "python",
            tree_sitter_python::LANGUAGE.into(),
            tree_sitter_python::HIGHLIGHTS_QUERY,
        ),
        Language::Json => (
            &JSON,
            "json",
            tree_sitter_json::LANGUAGE.into(),
            tree_sitter_json::HIGHLIGHTS_QUERY,
        ),
        Language::Toml => (
            &TOML,
            "toml",
            tree_sitter_toml_ng::LANGUAGE.into(),
            tree_sitter_toml_ng::HIGHLIGHTS_QUERY,
        ),
        Language::Bash => (
            &BASH,
            "bash",
            tree_sitter_bash::LANGUAGE.into(),
            tree_sitter_bash::HIGHLIGHT_QUERY,
        ),
        Language::Markdown => (
            &MARKDOWN,
            "markdown",
            tree_sitter_md::LANGUAGE.into(),
            tree_sitter_md::HIGHLIGHT_QUERY_BLOCK,
        ),
        Language::Diff | Language::Sql => return None,
    };
    Some(cell.get_or_init(|| {
        let mut config = HighlightConfiguration::new(grammar, name, query, "", "")
            .expect("bundled highlight query must compile");
        config.configure(CAPTURE_NAMES);
        config
    }))
}

/// Highlights `text` as `lang`. Returns nothing for texts of 1 MB or more.
pub fn highlight(lang: Language, text: &str) -> Vec<Span> {
    if text.len() >= MAX_HIGHLIGHT_BYTES {
        return Vec::new();
    }
    match lang {
        Language::Diff => return diff_spans(text),
        Language::Sql => return sql_spans(text),
        _ => {}
    }
    let Some(config) = config(lang) else {
        return Vec::new();
    };
    let mut highlighter = Highlighter::new();
    let Ok(events) = highlighter.highlight(config, text.as_bytes(), None, |_| None) else {
        return Vec::new();
    };
    // Each start pushes the capture it opens; the innermost (last) one colours the source.
    let mut stack: Vec<usize> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    for event in events {
        match event {
            Ok(HighlightEvent::HighlightStart(h)) => stack.push(h.0),
            Ok(HighlightEvent::HighlightEnd) => {
                stack.pop();
            }
            Ok(HighlightEvent::Source { start, end }) => {
                if let (true, Some(&index)) = (start < end, stack.last()) {
                    spans.push((start..end, CAPTURE_NAMES[index]));
                }
            }
            Err(_) => break,
        }
    }
    spans
}

/// SQLite's keywords (from draft PR #8's SQL highlighter), upper case and sorted. NULL, TRUE,
/// FALSE and the CURRENT_ values are constants, not keywords.
const SQL_KEYWORDS: &[&str] = &[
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
    "MATERIALIZED",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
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
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "STRICT",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TIES",
    "TO",
    "TRANSACTION",
    "TRIGGER",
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

/// Colours for SQL: keywords, strings and blobs, quoted names, numbers, comments, parameters,
/// constants and operators. A lexer, not a parser: an unfinished string or comment runs to the
/// end, as SQLite would read it. Ported from draft PR #8 (`pane/highlight.rs`).
fn sql_spans(text: &str) -> Vec<Span> {
    let bytes = text.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    // The end of a run closed by `close`, where a doubled `close` is an escaped one.
    let closed_by = |from: usize, close: u8| {
        let mut i = from;
        while i < bytes.len() {
            if bytes[i] == close {
                if close != b']' && bytes.get(i + 1) == Some(&close) {
                    i += 2;
                    continue;
                }
                return i + 1;
            }
            i += 1;
        }
        bytes.len()
    };
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let start = i;
        let capture = match b {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = text[i..].find('\n').map_or(bytes.len(), |n| i + n);
                "comment"
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = text[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |n| i + 2 + n + 2);
                "comment"
            }
            b'\'' => {
                i = closed_by(i + 1, b'\'');
                "string"
            }
            b'x' | b'X' if bytes.get(i + 1) == Some(&b'\'') => {
                i = closed_by(i + 2, b'\'');
                "string"
            }
            b'"' | b'`' => {
                i = closed_by(i + 1, b);
                "property"
            }
            b'[' => {
                i = closed_by(i + 1, b']');
                "property"
            }
            b'0'..=b'9' => {
                i += 1;
                while i < bytes.len() {
                    let c = bytes[i];
                    let sign = matches!(c, b'+' | b'-') && matches!(bytes[i - 1], b'e' | b'E');
                    if word(c) || c == b'.' || (sign && !text[start..i].starts_with("0x")) {
                        i += 1;
                    } else {
                        break;
                    }
                }
                "number"
            }
            b'.' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                i += 1;
                while i < bytes.len() && (word(bytes[i]) || bytes[i] == b'.') {
                    i += 1;
                }
                "number"
            }
            b'?' | b':' | b'@' | b'$' => {
                i += 1;
                while i < bytes.len() && word(bytes[i]) {
                    i += 1;
                }
                if i == start + 1 && b != b'?' {
                    continue;
                }
                "variable"
            }
            _ if word(b) => {
                while i < bytes.len() && word(bytes[i]) {
                    i += 1;
                }
                let upper = text[start..i].to_ascii_uppercase();
                if matches!(
                    upper.as_str(),
                    "NULL"
                        | "TRUE"
                        | "FALSE"
                        | "CURRENT_DATE"
                        | "CURRENT_TIME"
                        | "CURRENT_TIMESTAMP"
                ) {
                    "constant.builtin"
                } else if SQL_KEYWORDS.binary_search(&upper.as_str()).is_ok() {
                    "keyword"
                } else {
                    continue;
                }
            }
            _ if is_sql_operator(b) => {
                // `>=`, `<>`, `||` are one run; a comment after them is not part of it.
                i += 1;
                while i < bytes.len()
                    && is_sql_operator(bytes[i])
                    && !matches!(&bytes[i..], [b'-', b'-', ..] | [b'/', b'*', ..])
                {
                    i += 1;
                }
                "operator"
            }
            _ => {
                // One whole character, so ranges stay on character boundaries.
                i += text[i..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
        };
        spans.push((start..i, capture));
    }
    spans
}

fn is_sql_operator(b: u8) -> bool {
    matches!(
        b,
        b'=' | b'<' | b'>' | b'!' | b'|' | b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'~'
    )
}

/// Colours for unified diff text, line by line: added green, removed red, hunk headers cyan,
/// file and index headers bold.
fn diff_spans(text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        let capture = if content.starts_with("@@") {
            Some("diff.hunk")
        } else if ["+++", "---", "diff ", "index "]
            .iter()
            .any(|p| content.starts_with(p))
        {
            Some("diff.header")
        } else if content.starts_with('+') {
            Some("diff.plus")
        } else if content.starts_with('-') {
            Some("diff.minus")
        } else {
            None
        };
        if let (Some(capture), false) = (capture, content.is_empty()) {
            spans.push((offset..offset + content.len(), capture));
        }
        offset += line.len();
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::Buffer;
    use std::time::Instant;

    fn text_of(spans: &[Span], text: &str) -> Vec<(String, &'static str)> {
        spans
            .iter()
            .map(|(range, name)| (text[range.clone()].to_string(), *name))
            .collect()
    }

    fn has(spans: &[(String, &'static str)], text: &str, capture: &str) -> bool {
        spans.iter().any(|(t, c)| t == text && *c == capture)
    }

    #[test]
    fn sql_keywords_are_sorted_upper_case_and_unique() {
        assert!(SQL_KEYWORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(SQL_KEYWORDS
            .iter()
            .all(|k| k.chars().all(|c| c.is_ascii_uppercase())));
    }

    #[test]
    fn sql_is_coloured_by_its_lexer() {
        let text = "select \"a\"\"b\", [c d], `e`, 'it''s', x'0A', 12, 3.5e-2, .5, 0x1F, null\n\
                    FROM t -- note\nWHERE x >= :name AND y <> ?2 /* block */ || 'open";
        assert_eq!(Language::from_extension("sql"), Some(Language::Sql));
        let spans = text_of(&highlight(Language::Sql, text), text);
        for (part, capture) in [
            ("select", "keyword"),
            ("FROM", "keyword"),
            ("\"a\"\"b\"", "property"),
            ("[c d]", "property"),
            ("`e`", "property"),
            ("'it''s'", "string"),
            ("x'0A'", "string"),
            ("12", "number"),
            ("3.5e-2", "number"),
            (".5", "number"),
            ("0x1F", "number"),
            ("null", "constant.builtin"),
            ("-- note", "comment"),
            ("/* block */", "comment"),
            (">=", "operator"),
            (":name", "variable"),
            ("?2", "variable"),
            ("'open", "string"),
            ("<>", "operator"),
            ("||", "operator"),
        ] {
            assert!(
                has(&spans, part, capture),
                "{part} as {capture} in {spans:?}"
            );
        }
        assert!(
            !spans.iter().any(|(t, _)| t == "t" || t == "x"),
            "names are plain"
        );
        // Ranges never split a character, and do not overlap.
        let text = "SELECT 'é' AS «x», 名前 FROM t";
        let spans = highlight(Language::Sql, text);
        assert!(spans.windows(2).all(|w| w[0].0.end <= w[1].0.start));
        assert!(spans
            .iter()
            .all(|(r, _)| text.is_char_boundary(r.start) && text.is_char_boundary(r.end)));
    }

    #[test]
    fn language_is_detected_by_extension() {
        let cases = [
            ("src/main.rs", Some(Language::Rust)),
            ("tool.py", Some(Language::Python)),
            ("a/b.JSON", Some(Language::Json)),
            ("Cargo.toml", Some(Language::Toml)),
            ("build.sh", Some(Language::Bash)),
            ("run.bash", Some(Language::Bash)),
            ("README.md", Some(Language::Markdown)),
            ("x.patch", Some(Language::Diff)),
            ("notes.txt", None),
            ("Makefile", None),
        ];
        for (path, want) in cases {
            assert_eq!(Language::from_path(Path::new(path)), want, "{path}");
        }
        assert_eq!(Language::Rust.name(), "rust");
    }

    #[test]
    fn rust_keywords_and_strings_get_spans() {
        let text = "fn main() {\n    let s = \"hi\";\n}\n";
        let spans = text_of(&highlight(Language::Rust, text), text);
        assert!(has(&spans, "fn", "keyword"), "{spans:?}");
        assert!(has(&spans, "\"hi\"", "string"), "{spans:?}");
        assert!(has(&spans, "main", "function"), "{spans:?}");
    }

    #[test]
    fn json_strings_get_string_spans() {
        let text = "{\"name\": \"robotou\", \"n\": 3}";
        let spans = text_of(&highlight(Language::Json, text), text);
        assert!(has(&spans, "\"robotou\"", "string"), "{spans:?}");
        assert!(has(&spans, "3", "number"), "{spans:?}");
    }

    #[test]
    fn every_grammar_compiles_and_highlights_something() {
        let samples = [
            (Language::Python, "def f(x):\n    return 'a'  # note\n"),
            (Language::Toml, "[pkg]\nname = \"x\"\n"),
            (Language::Bash, "if true; then echo \"hi\"; fi\n"),
            (Language::Markdown, "# Title\n\n- item\n"),
        ];
        for (lang, text) in samples {
            let spans = highlight(lang, text);
            assert!(!spans.is_empty(), "{} gave no spans", lang.name());
        }
        let py = text_of(&highlight(Language::Python, samples[0].1), samples[0].1);
        assert!(has(&py, "def", "keyword"), "{py:?}");
        assert!(has(&py, "# note", "comment"), "{py:?}");
    }

    #[test]
    fn diff_lines_are_coloured_without_a_grammar() {
        let text =
            "diff --git a/x b/x\nindex 1..2\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n same\n";
        let spans = text_of(&highlight(Language::Diff, text), text);
        assert!(has(&spans, "diff --git a/x b/x", "diff.header"));
        assert!(has(&spans, "index 1..2", "diff.header"));
        assert!(has(&spans, "@@ -1 +1 @@", "diff.hunk"));
        assert!(has(&spans, "-old", "diff.minus"));
        assert!(has(&spans, "+new", "diff.plus"));
        assert!(
            !spans.iter().any(|(t, _)| t.contains("same")),
            "context lines are plain"
        );
    }

    #[test]
    fn files_over_one_megabyte_are_not_highlighted() {
        let big = "fn a() {}\n".repeat(MAX_HIGHLIGHT_BYTES / 10 + 1);
        assert!(big.len() >= MAX_HIGHLIGHT_BYTES);
        assert!(highlight(Language::Rust, &big).is_empty());
    }

    #[test]
    fn plain_text_has_no_language() {
        let buf = Buffer::from_text(Some("notes.txt".into()), "fn x");
        assert_eq!(buf.language, None);
        let rust = Buffer::from_text(Some("lib.rs".into()), "fn x");
        assert_eq!(rust.language, Some(Language::Rust));
    }

    #[test]
    fn whole_text_highlight_timing_for_a_3000_line_file() {
        // Measured, not asserted: timing depends on the machine and the build profile.
        let line = "pub fn compute(a: u32, b: &str) -> Option<u32> { if a > 3 { Some(a * 2) } else { None } }\n";
        let text = line.repeat(3000);
        // The first call also compiles the grammar's query; time a warm call.
        highlight(Language::Rust, "fn warm() {}");
        let start = Instant::now();
        let spans = highlight(Language::Rust, &text);
        let elapsed = start.elapsed();
        eprintln!(
            "whole-text highlight: 3000 lines ({} KB) -> {} spans in {:?}",
            text.len() / 1024,
            spans.len(),
            elapsed
        );
        assert!(!spans.is_empty());
    }
}
