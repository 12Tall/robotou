//! Splits a script into statements and classifies each one.
//!
//! The lexer understands `'…'` strings with `''` escapes, `"…"`, `` `…` `` and `[…]`
//! identifiers, `--` and `/* */` comments. A `;` ends a statement except inside a
//! `CREATE [TEMP] TRIGGER … BEGIN … END` body, where `CASE … END` nests.

use std::ops::Range;

/// One statement of a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    /// Source text from the first token to the terminating `;` (inclusive) or the end.
    pub text: String,
    /// Byte range of [`Stmt::text`] in the script.
    pub range: Range<usize>,
    /// 0-based line of the first token.
    pub start_line: usize,
    /// 0-based line of the last byte of the statement.
    pub end_line: usize,
}

/// What a statement does, for the safety rules and the result pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Returns rows: SELECT, WITH … SELECT, VALUES, EXPLAIN, PRAGMA without `=`.
    Read,
    /// Changes data: INSERT, UPDATE, DELETE, REPLACE, and WITH … of those.
    Write,
    /// CREATE, DROP, ALTER.
    Ddl,
    /// BEGIN, COMMIT, END, ROLLBACK, SAVEPOINT, RELEASE.
    Transaction,
    /// Anything else: PRAGMA with `=`, ATTACH, VACUUM, ANALYZE …
    Other,
}

/// Splits `sql` into statements. Empty statements (stray `;`, comments only) are dropped.
pub fn split(sql: &str) -> Vec<Stmt> {
    let newlines: Vec<usize> = sql
        .bytes()
        .enumerate()
        .filter_map(|(i, b)| (b == b'\n').then_some(i))
        .collect();
    let line_of = |offset: usize| newlines.partition_point(|&nl| nl < offset);

    let mut out = Vec::new();
    let mut cur: Vec<Tok> = Vec::new();
    let mut body = Body::default();
    let flush = |cur: &mut Vec<Tok>, end: usize, out: &mut Vec<Stmt>| {
        let first = cur[0].start;
        out.push(Stmt {
            text: sql[first..end].to_string(),
            range: first..end,
            start_line: line_of(first),
            end_line: line_of(end.saturating_sub(1).max(first)),
        });
        cur.clear();
    };

    for tok in lex(sql) {
        if tok.kind == TokKind::Punct(';') {
            if cur.is_empty() {
                continue;
            }
            let in_body = is_trigger(sql, &cur) && body.begun && !body.closed;
            if in_body {
                cur.push(tok);
            } else {
                flush(&mut cur, tok.end, &mut out);
                body = Body::default();
            }
            continue;
        }
        cur.push(tok);
        if is_trigger(sql, &cur) {
            body.feed(sql, tok);
        }
    }
    if !cur.is_empty() {
        let end = cur[cur.len() - 1].end;
        flush(&mut cur, end, &mut out);
    }
    out
}

/// The statement whose range contains `offset` (both ends inclusive, so a cursor just after
/// the `;` still belongs to it). `None` in blank space or comments between statements.
pub fn statement_at(stmts: &[Stmt], offset: usize) -> Option<&Stmt> {
    stmts
        .iter()
        .find(|s| s.range.start <= offset && offset <= s.range.end)
}

/// Classifies one statement.
pub fn classify(stmt: &Stmt) -> Kind {
    classify_sql(&stmt.text)
}

/// Classifies statement text (one statement; the first keyword decides, WITH looks past its
/// common table expressions).
pub fn classify_sql(sql: &str) -> Kind {
    let toks = lex(sql);
    let Some(first) = word(sql, &toks, 0) else {
        return Kind::Other;
    };
    match first.to_ascii_uppercase().as_str() {
        "SELECT" | "VALUES" | "EXPLAIN" => Kind::Read,
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" => Kind::Write,
        "CREATE" | "DROP" | "ALTER" => Kind::Ddl,
        "BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => Kind::Transaction,
        "PRAGMA" => {
            if toks.iter().any(|t| t.kind == TokKind::Punct('=')) {
                Kind::Other
            } else {
                Kind::Read
            }
        }
        "WITH" => match main_keyword(sql, &toks) {
            Some(idx) => match word(sql, &toks, idx)
                .map(str::to_ascii_uppercase)
                .as_deref()
            {
                Some("SELECT" | "VALUES") => Kind::Read,
                Some("INSERT" | "UPDATE" | "DELETE" | "REPLACE") => Kind::Write,
                _ => Kind::Other,
            },
            None => Kind::Other,
        },
        _ => Kind::Other,
    }
}

/// True for `UPDATE` or `DELETE` (also after a WITH clause) with no `WHERE` at the top level
/// of the statement. Subqueries and CTE bodies are inside parentheses and do not count.
pub fn is_unbounded_write(stmt: &Stmt) -> bool {
    if classify(stmt) != Kind::Write {
        return false;
    }
    let toks = lex(&stmt.text);
    let Some(idx) = main_keyword(&stmt.text, &toks) else {
        return false;
    };
    let keyword = word(&stmt.text, &toks, idx)
        .unwrap_or("")
        .to_ascii_uppercase();
    if keyword != "UPDATE" && keyword != "DELETE" {
        return false;
    }
    let mut depth = 0i32;
    for tok in &toks[idx + 1..] {
        match tok.kind {
            TokKind::Punct('(') => depth += 1,
            TokKind::Punct(')') => depth -= 1,
            TokKind::Word
                if depth == 0 && stmt.text[tok.start..tok.end].eq_ignore_ascii_case("WHERE") =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

/// The first keyword of a statement, upper case (`None` if it does not start with a word).
pub fn leading_keyword(sql: &str) -> Option<String> {
    let toks = lex(sql);
    word(sql, &toks, 0).map(str::to_ascii_uppercase)
}

// ---- lexer -------------------------------------------------------------------------------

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

/// Index of the statement keyword that a WITH clause leads to: the first SELECT / VALUES /
/// INSERT / UPDATE / DELETE / REPLACE outside parentheses. For other statements, index 0.
fn main_keyword(sql: &str, toks: &[Tok]) -> Option<usize> {
    let first = word(sql, toks, 0)?.to_ascii_uppercase();
    if first != "WITH" {
        return Some(0);
    }
    let mut depth = 0i32;
    for (idx, tok) in toks.iter().enumerate().skip(1) {
        match tok.kind {
            TokKind::Punct('(') => depth += 1,
            TokKind::Punct(')') => depth -= 1,
            TokKind::Word if depth == 0 => {
                let w = sql[tok.start..tok.end].to_ascii_uppercase();
                if matches!(
                    w.as_str(),
                    "SELECT" | "VALUES" | "INSERT" | "UPDATE" | "DELETE" | "REPLACE"
                ) {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// The expression of every `CHECK (…)` clause in a CREATE statement (column or table level),
/// without the keyword and the outer parentheses. Unbalanced clauses are skipped.
pub(crate) fn check_clauses(sql: &str) -> Vec<String> {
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

/// `CREATE [TEMP|TEMPORARY] TRIGGER …` with the tokens seen so far.
fn is_trigger(sql: &str, toks: &[Tok]) -> bool {
    if word(sql, toks, 0).map(str::to_ascii_uppercase).as_deref() != Some("CREATE") {
        return false;
    }
    match word(sql, toks, 1).map(str::to_ascii_uppercase).as_deref() {
        Some("TRIGGER") => true,
        Some("TEMP" | "TEMPORARY") => {
            word(sql, toks, 2).map(str::to_ascii_uppercase).as_deref() == Some("TRIGGER")
        }
        _ => false,
    }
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

    fn kind(sql: &str) -> Kind {
        classify_sql(sql)
    }

    #[test]
    fn splits_plain_statements_and_drops_empty_ones() {
        assert_eq!(
            texts("SELECT 1; ;; SELECT 2"),
            vec!["SELECT 1;", "SELECT 2"]
        );
        assert!(split("  -- nothing\n /* here */ ; ").is_empty());
    }

    #[test]
    fn semicolons_inside_strings_identifiers_and_comments_do_not_split() {
        let sql =
            "SELECT 'a;b', 'it''s;x'; SELECT \"c;d\", `e;f`, [g;h]; -- one; two\nSELECT /* ; */ 3";
        let parts = texts(sql);
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert_eq!(parts[0], "SELECT 'a;b', 'it''s;x';");
        assert_eq!(parts[1], "SELECT \"c;d\", `e;f`, [g;h];");
        assert_eq!(parts[2], "SELECT /* ; */ 3");
    }

    #[test]
    fn ranges_and_lines_are_reported() {
        let sql = "-- head\nSELECT 1;\n\nUPDATE t\n  SET a = 1;";
        let stmts = split(sql);
        assert_eq!(stmts.len(), 2);
        assert_eq!(&sql[stmts[0].range.clone()], "SELECT 1;");
        assert_eq!((stmts[0].start_line, stmts[0].end_line), (1, 1));
        assert_eq!((stmts[1].start_line, stmts[1].end_line), (3, 4));
        assert_eq!(&sql[stmts[1].range.clone()], "UPDATE t\n  SET a = 1;");
    }

    #[test]
    fn statement_at_finds_the_cursor_statement() {
        let sql = "SELECT 1;\nSELECT 2";
        let stmts = split(sql);
        assert_eq!(statement_at(&stmts, 3).unwrap().text, "SELECT 1;");
        assert_eq!(statement_at(&stmts, 9).unwrap().text, "SELECT 1;"); // just after the ';'
        assert_eq!(statement_at(&stmts, 14).unwrap().text, "SELECT 2");
        assert!(statement_at(&[], 0).is_none());
    }

    #[test]
    fn trigger_bodies_are_one_statement() {
        let sql = "CREATE TRIGGER t1 AFTER INSERT ON a BEGIN\n  INSERT INTO b VALUES (1);\n  UPDATE c SET x = CASE WHEN 1 THEN 2 ELSE 3 END;\nEND;\nSELECT 9;";
        let parts = split(sql);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].text.starts_with("CREATE TRIGGER"));
        assert!(parts[0].text.ends_with("END;"));
        assert_eq!(parts[1].text, "SELECT 9;");
        assert_eq!(kind(&parts[0].text), Kind::Ddl);
    }

    #[test]
    fn temp_trigger_and_trigger_without_semicolon_at_eof() {
        let parts = texts("CREATE TEMP TRIGGER x BEFORE DELETE ON t BEGIN SELECT 1; SELECT 2; END");
        assert_eq!(parts.len(), 1);
        assert!(parts[0].ends_with("END"));
    }

    #[test]
    fn begin_transaction_is_not_a_trigger_body() {
        assert_eq!(texts("BEGIN; SELECT 1; COMMIT;").len(), 3);
    }

    #[test]
    fn classifies_by_leading_keyword() {
        assert_eq!(kind("select 1"), Kind::Read);
        assert_eq!(kind("  VALUES (1)"), Kind::Read);
        assert_eq!(kind("EXPLAIN QUERY PLAN SELECT 1"), Kind::Read);
        assert_eq!(kind("pragma table_info(users)"), Kind::Read);
        assert_eq!(kind("PRAGMA foreign_keys = ON"), Kind::Other);
        assert_eq!(kind("insert into t values (1)"), Kind::Write);
        assert_eq!(kind("Replace INTO t VALUES (1)"), Kind::Write);
        assert_eq!(kind("create table t(x)"), Kind::Ddl);
        assert_eq!(kind("DROP VIEW v"), Kind::Ddl);
        assert_eq!(kind("alter table t add column y"), Kind::Ddl);
        assert_eq!(kind("begin immediate"), Kind::Transaction);
        assert_eq!(kind("END TRANSACTION"), Kind::Transaction);
        assert_eq!(kind("savepoint s1"), Kind::Transaction);
        assert_eq!(kind("ATTACH 'x.db' AS x"), Kind::Other);
        assert_eq!(kind("VACUUM"), Kind::Other);
        assert_eq!(kind("-- only a comment"), Kind::Other);
    }

    #[test]
    fn with_clauses_are_classified_by_their_main_statement() {
        assert_eq!(kind("WITH a AS (SELECT 1) SELECT * FROM a"), Kind::Read);
        assert_eq!(kind("with recursive n(x) as (select 1 union all select x+1 from n where x < 5) select x from n"), Kind::Read);
        assert_eq!(
            kind("WITH a AS (SELECT 1 AS x) DELETE FROM t WHERE id IN (SELECT x FROM a)"),
            Kind::Write
        );
        assert_eq!(kind("WITH a AS (SELECT 1) UPDATE t SET x = 1"), Kind::Write);
        assert_eq!(
            kind("WITH a(x) AS (VALUES (1)) INSERT INTO t SELECT x FROM a"),
            Kind::Write
        );
        assert_eq!(kind("WITH a AS (SELECT 1) PRAGMA x"), Kind::Other);
    }

    #[test]
    fn identifiers_named_like_keywords_do_not_confuse_classification() {
        assert_eq!(kind("SELECT \"delete\" FROM \"update\""), Kind::Read);
        assert_eq!(
            kind("WITH \"select\" AS (SELECT 1) SELECT * FROM \"select\""),
            Kind::Read
        );
    }

    fn unbounded(sql: &str) -> bool {
        let stmts = split(sql);
        assert_eq!(stmts.len(), 1, "{sql}");
        is_unbounded_write(&stmts[0])
    }

    #[test]
    fn unbounded_write_detection() {
        assert!(unbounded("UPDATE t SET a = 1"));
        assert!(unbounded("delete from t"));
        assert!(unbounded("DELETE FROM t LIMIT 10"));
        assert!(!unbounded("UPDATE t SET a = 1 WHERE id = 2"));
        assert!(!unbounded(
            "delete from t where x in (select y from u where z = 1)"
        ));
        // WHERE only inside a subquery in the SET list does not bound the update.
        assert!(unbounded(
            "UPDATE t SET a = (SELECT max(b) FROM u WHERE u.k = 1)"
        ));
        assert!(!unbounded(
            "WITH c AS (SELECT 1 WHERE 1) UPDATE t SET a = 1 WHERE id IN (SELECT * FROM c)"
        ));
        assert!(unbounded("WITH c AS (SELECT 1 WHERE 1) DELETE FROM t"));
        assert!(!unbounded("INSERT INTO t SELECT * FROM u WHERE 1"));
        assert!(!unbounded("SELECT * FROM t"));
        // A quoted identifier named like the keyword is not a clause.
        assert!(unbounded("DELETE FROM \"where\""));
    }

    #[test]
    fn leading_keyword_is_upper_case() {
        assert_eq!(leading_keyword("  update t"), Some("UPDATE".to_string()));
        assert_eq!(leading_keyword("'x'"), None);
    }

    #[test]
    fn blob_and_escaped_quotes_are_lexed_as_strings() {
        let parts = texts("SELECT X'0a;0b'; SELECT 'a''; b'; SELECT 3");
        assert_eq!(parts.len(), 3, "{parts:?}");
    }

    #[test]
    fn unicode_identifiers_are_kept_whole() {
        let parts = texts("SELECT 名前 FROM 表; SELECT 2");
        assert_eq!(parts, vec!["SELECT 名前 FROM 表;", "SELECT 2"]);
    }

    #[test]
    fn unterminated_string_runs_to_end() {
        let parts = texts("SELECT 'abc; SELECT 2;");
        assert_eq!(parts.len(), 1);
    }
}
