//! Splits a script into statements, so the SQL pane can run the statement under the cursor or
//! every statement in turn, and finds the CHECK clauses of a CREATE statement. Ported from draft PR #8 (`sqlsplit.rs`); see
//! `docs/milestones/m6-sql-port.md`.
//!
//! The lexer understands `'…'` strings (and `x'…'` blobs) with `''` escapes, `"…"`, `` `…` ``
//! and `[…]` identifiers, `--` and `/* */` comments. A `;` ends a statement except inside a
//! `CREATE [TEMP] TRIGGER … BEGIN … END` body, where `CASE … END` nests. This only decides
//! where statements start and end; SQLite still parses and checks each one when it runs.

use std::ops::Range;

/// One statement of a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// Source text from the first token to the terminating `;` (inclusive) or the end.
    pub text: String,
    /// Byte range of [`Statement::text`] in the script.
    pub range: Range<usize>,
}

/// Splits `sql` into statements. Empty statements (a stray `;`, only comments) are dropped.
pub fn split(sql: &str) -> Vec<Statement> {
    let mut out = Vec::new();
    let mut current: Vec<Tok> = Vec::new();
    let mut body = Body::default();
    let flush = |current: &mut Vec<Tok>, end: usize, out: &mut Vec<Statement>| {
        let start = current[0].start;
        out.push(Statement {
            text: sql[start..end].to_string(),
            range: start..end,
        });
        current.clear();
    };
    for tok in lex(sql) {
        if tok.kind == TokKind::Punct(';') {
            if current.is_empty() {
                continue;
            }
            if is_trigger(sql, &current) && body.begun && !body.closed {
                current.push(tok);
            } else {
                flush(&mut current, tok.end, &mut out);
                body = Body::default();
            }
            continue;
        }
        current.push(tok);
        if is_trigger(sql, &current) {
            body.feed(sql, tok);
        }
    }
    if let Some(last) = current.last() {
        let end = last.end;
        flush(&mut current, end, &mut out);
    }
    out
}

/// The statement to run for a cursor at byte `offset`: the one containing it (a cursor just
/// after the `;` still belongs to it), else the last one before it, else the first. `None` only
/// when there are no statements.
pub fn statement_at(statements: &[Statement], offset: usize) -> Option<&Statement> {
    statements
        .iter()
        .rev()
        .find(|s| s.range.start <= offset)
        .or(statements.first())
}

/// The expression of every `CHECK (…)` clause in a CREATE statement (column or table level),
/// without the keyword and the outer parentheses. Unbalanced clauses are skipped.
pub fn check_clauses(sql: &str) -> Vec<String> {
    let toks = lex(sql);
    let mut out = Vec::new();
    for (i, tok) in toks.iter().enumerate() {
        let is_check =
            tok.kind == TokKind::Word && sql[tok.start..tok.end].eq_ignore_ascii_case("CHECK");
        let Some(open) = toks.get(i + 1).filter(|t| t.kind == TokKind::Punct('(')) else {
            continue;
        };
        if !is_check {
            continue;
        }
        let mut depth = 0i32;
        for close in &toks[i + 1..] {
            match close.kind {
                TokKind::Punct('(') => depth += 1,
                TokKind::Punct(')') => {
                    depth -= 1;
                    if depth == 0 {
                        out.push(sql[open.end..close.start].trim().to_string());
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Word,
    Quoted,
    Str,
    Num,
    Punct(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
}

fn lex(sql: &str) -> Vec<Tok> {
    let b = sql.as_bytes();
    let len = b.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < len {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < len && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < len && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        let start = i;
        let (kind, end) = if (c == b'x' || c == b'X') && b.get(i + 1) == Some(&b'\'') {
            (TokKind::Str, quoted_end(b, i + 1, b'\''))
        } else {
            match c {
                b'\'' => (TokKind::Str, quoted_end(b, i, b'\'')),
                b'"' | b'`' => (TokKind::Quoted, quoted_end(b, i, c)),
                b'[' => {
                    let end = b[i + 1..]
                        .iter()
                        .position(|&x| x == b']')
                        .map_or(len, |p| i + 1 + p + 1);
                    (TokKind::Quoted, end)
                }
                _ if c.is_ascii_digit() => {
                    let mut j = i;
                    while j < len && (b[j].is_ascii_alphanumeric() || b[j] == b'.' || b[j] == b'_')
                    {
                        j += 1;
                    }
                    (TokKind::Num, j)
                }
                _ if is_word_start(c) => {
                    let mut j = i;
                    while j < len && is_word_byte(b[j]) {
                        j += 1;
                    }
                    (TokKind::Word, j)
                }
                // Other bytes are ASCII here: multi-byte characters start words.
                _ => (TokKind::Punct(c as char), i + 1),
            }
        };
        out.push(Tok { kind, start, end });
        i = end;
    }
    out
}

/// `open` is the index of the opening quote; returns the index just past the closing one.
/// A doubled quote inside is an escape. An unterminated literal runs to the end.
fn quoted_end(b: &[u8], open: usize, quote: u8) -> usize {
    let mut i = open + 1;
    while i < b.len() {
        if b[i] == quote {
            if b.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    b.len()
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

fn word<'a>(sql: &'a str, toks: &[Tok], index: usize) -> Option<&'a str> {
    let tok = toks.get(index)?;
    (tok.kind == TokKind::Word).then(|| &sql[tok.start..tok.end])
}

/// `CREATE [TEMP|TEMPORARY] TRIGGER …` with the tokens seen so far.
fn is_trigger(sql: &str, toks: &[Tok]) -> bool {
    let is = |index: usize, words: &[&str]| {
        word(sql, toks, index).is_some_and(|w| words.iter().any(|x| w.eq_ignore_ascii_case(x)))
    };
    is(0, &["CREATE"])
        && (is(1, &["TRIGGER"]) || (is(1, &["TEMP", "TEMPORARY"]) && is(2, &["TRIGGER"])))
}

/// Where a trigger statement is: before its body, inside it, or after its closing END.
#[derive(Debug, Default)]
struct Body {
    begun: bool,
    closed: bool,
    case_depth: u32,
}

impl Body {
    fn feed(&mut self, sql: &str, tok: Tok) {
        if tok.kind != TokKind::Word {
            return;
        }
        let w = &sql[tok.start..tok.end];
        if w.eq_ignore_ascii_case("CASE") {
            self.case_depth += 1;
        } else if w.eq_ignore_ascii_case("END") {
            if self.case_depth > 0 {
                self.case_depth -= 1;
            } else if self.begun {
                self.closed = true;
            }
        } else if w.eq_ignore_ascii_case("BEGIN") && !self.begun && self.case_depth == 0 {
            self.begun = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<String> {
        split(sql).into_iter().map(|s| s.text).collect()
    }

    #[test]
    fn splits_plain_statements_and_drops_empty_ones() {
        assert_eq!(texts("SELECT 1; ;; SELECT 2"), ["SELECT 1;", "SELECT 2"]);
        assert!(split("  -- nothing\n /* here */ ; ").is_empty());
    }

    #[test]
    fn semicolons_inside_strings_identifiers_and_comments_do_not_split() {
        let sql =
            "SELECT 'a;b', 'it''s;x'; SELECT \"c;d\", `e;f`, [g;h]; -- one; two\nSELECT /* ; */ 3";
        assert_eq!(
            texts(sql),
            [
                "SELECT 'a;b', 'it''s;x';",
                "SELECT \"c;d\", `e;f`, [g;h];",
                "SELECT /* ; */ 3"
            ]
        );
        assert_eq!(texts("SELECT X'0a;0b'; SELECT 'a''; b'; SELECT 3").len(), 3);
        assert_eq!(
            texts("SELECT 'abc; SELECT 2;").len(),
            1,
            "unterminated string"
        );
        assert_eq!(
            texts("SELECT 名前 FROM 表; SELECT 2"),
            ["SELECT 名前 FROM 表;", "SELECT 2"]
        );
    }

    #[test]
    fn ranges_point_into_the_script() {
        let sql = "-- head\nSELECT 1;\n\nUPDATE t\n  SET a = 1;";
        let statements = split(sql);
        assert_eq!(&sql[statements[0].range.clone()], "SELECT 1;");
        assert_eq!(&sql[statements[1].range.clone()], "UPDATE t\n  SET a = 1;");
    }

    #[test]
    fn statement_at_prefers_the_statement_under_or_before_the_cursor() {
        let sql = "-- a\nSELECT 1;\n\nSELECT 2\n";
        let statements = split(sql);
        let at = |offset| statement_at(&statements, offset).unwrap().text.clone();
        assert_eq!(at(0), "SELECT 1;", "before the first: the first");
        assert_eq!(at(8), "SELECT 1;");
        assert_eq!(at(14), "SELECT 1;", "just after the ';'");
        assert_eq!(at(15), "SELECT 1;", "blank line after it");
        assert_eq!(at(16), "SELECT 2");
        assert_eq!(at(sql.len()), "SELECT 2", "end of the script");
        assert!(statement_at(&[], 0).is_none());
    }

    #[test]
    fn trigger_bodies_are_one_statement() {
        let sql = "CREATE TRIGGER t1 AFTER INSERT ON a BEGIN\n  INSERT INTO b VALUES (1);\n  UPDATE c SET x = CASE WHEN 1 THEN 2 ELSE 3 END;\nEND;\nSELECT 9;";
        let parts = texts(sql);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].starts_with("CREATE TRIGGER") && parts[0].ends_with("END;"));
        assert_eq!(parts[1], "SELECT 9;");
        let parts = texts("create temp trigger x before delete on t begin select 1; select 2; end");
        assert_eq!(parts.len(), 1);
        assert_eq!(texts("BEGIN; SELECT 1; COMMIT;").len(), 3);
    }

    #[test]
    fn check_clauses_are_found_at_column_and_table_level() {
        let sql = "CREATE TABLE t(\n  a INT CHECK (a > 0),\n  b TEXT CHECK(length(b) < 5 AND b <> ')'),\n  \"check\" INT,\n  CONSTRAINT c CHECK ((a + 1) * 2 > 0),\n  -- CHECK (in a comment)\n  d INT CHECK (d > 0\n)";
        assert_eq!(
            check_clauses(sql),
            [
                "a > 0",
                "length(b) < 5 AND b <> ')'",
                "(a + 1) * 2 > 0",
                "d > 0"
            ]
        );
        assert!(check_clauses("CREATE TABLE t(x)").is_empty());
        assert!(
            check_clauses("CREATE TABLE t(a CHECK (a > (0)").is_empty(),
            "unbalanced"
        );
    }
}
