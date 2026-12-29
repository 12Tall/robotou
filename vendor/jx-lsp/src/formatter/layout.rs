//! Edit gaps, not an AST pretty-print: the original spelling of literals,
//! comments, interpolations and every line break survives unchanged.
use super::Options;
use crate::lexer::{Kind, Pos, Result, Token, lex, lex_with_migration};
use crate::syntax::{FormatMarks, format_marks};
use std::collections::BTreeMap;

pub(super) struct Parsed {
    tokens: Vec<Token>,
    marks: FormatMarks,
}

#[derive(PartialEq)]
struct Role {
    line: usize,
    end_line: usize,
    terminates: bool,
    function: bool,
    unary: bool,
    generic_angle: bool,
    // Includes the first token of a legacy single-statement body. Its
    // *end* alone cannot distinguish that body from a following statement.
    space_before: bool,
}

pub(super) struct Plan {
    pub text: String,
    pub reasons: BTreeMap<usize, Vec<&'static str>>,
    pub suggestions: Vec<(Pos, String)>,
}

// Templates are otherwise printed verbatim. Apply only lexer-identified
// operator edits before layout so nested interpolations migrate as well.
pub(super) fn migrate_equality(source: &str, positions: &mut Vec<Pos>) -> Result<String> {
    // Reject malformed input at the original columns, before shortening tokens.
    format_marks(&lex_with_migration(source, Some(positions))?)?;
    let mut cursor = Cursor {
        text: source,
        pos: Pos { line: 1, col: 1 },
    };
    let mut migrated = String::with_capacity(source.len() - positions.len());
    for &pos in positions.iter() {
        let before = cursor.until(Pos {
            col: pos.col + 3,
            ..pos
        });
        migrated.push_str(before.strip_suffix('=').unwrap());
    }
    migrated.push_str(cursor.text);
    Ok(migrated)
}

impl Parsed {
    pub fn new(source: &str) -> Result<Self> {
        let tokens = lex(source)?;
        let marks = format_marks(&tokens)?;
        Ok(Self { tokens, marks })
    }

    // Compare the actual parser's boundaries, not just a list stripped of
    // punctuation. An empty control body, for separator or fixed length is
    // significant; a newline before `[` is not necessarily a boundary.
    fn significant(&self) -> impl Iterator<Item = (&Kind, Role)> {
        self.tokens.iter().enumerate().filter_map(|(i, t)| {
            if t.kind == Kind::End
                || self.marks.empty.contains(&t.pos)
                || (t.kind == Kind::Symbol(";")
                    && i > 0
                    && self.marks.ends.contains(&self.tokens[i - 1].pos))
            {
                return None;
            }
            Some((
                &t.kind,
                Role {
                    line: t.pos.line,
                    end_line: t.end_line,
                    terminates: self.marks.ends.contains(&t.pos),
                    function: self.marks.functions.contains(&t.pos),
                    unary: self.marks.unary.contains(&t.pos),
                    generic_angle: self.marks.generic_angles.contains(&t.pos),
                    space_before: self.marks.space_before.contains(&t.pos),
                },
            ))
        })
    }

    pub fn equivalent(&self, other: &Self) -> bool {
        let mut new = other.significant();
        for (a, role) in self.significant() {
            let Some((b, new_role)) = new.next() else {
                return false;
            };
            if role != new_role {
                return false;
            }
            if a != b
                && !(role.function
                    && matches!((a,b), (Kind::Word(x),Kind::Word(y)) if x=="function" && y=="fn"))
            {
                return false;
            }
        }
        new.next().is_none()
    }

    fn optional(&self, i: usize, fix: bool) -> bool {
        if i == 0 || !self.marks.ends.contains(&self.tokens[i - 1].pos) {
            return false;
        }
        let prev = &self.tokens[i - 1];
        let Some(next) = self.tokens[i + 1..]
            .iter()
            .find(|t| !fix || !self.marks.empty.contains(&t.pos))
        else {
            return false;
        };
        if matches!(next.kind, Kind::End | Kind::Symbol("}")) {
            return true;
        }
        if next.pos.line == prev.end_line
            || matches!(&prev.kind,Kind::Word(w) if matches!(w.as_str(),"return"|"fn"|"struct"))
        {
            return false;
        }
        // Don't join postfix/index/call continuations or a legacy single
        // statement body to its condition. Treat all leading symbols as risky.
        !matches!(next.kind, Kind::Symbol(_))
    }

    pub fn render(&self, source: &str, opt: &Options) -> Plan {
        let mut cursor = Cursor {
            text: source,
            pos: Pos { line: 1, col: 1 },
        };
        let mut out = Printer::default();
        let mut plan = Plan {
            text: String::new(),
            reasons: BTreeMap::new(),
            suggestions: Vec::new(),
        };
        let mut i = 0;
        while i < self.tokens.len() {
            let token = &self.tokens[i];
            let p = token.pos;
            out.trivia(cursor.until(p));
            if token.kind == Kind::End {
                break;
            }
            let end = if matches!(token.kind, Kind::Template { tail: false, .. }) {
                template_end(&self.tokens, i)
            } else {
                i
            };
            let last = &self.tokens[end];
            let raw = cursor.until(Pos {
                line: last.end_line,
                col: last.end_col,
            });
            let mut text = raw;
            let mut reason = None;
            if raw == ";" {
                if self.marks.protected.contains(&p) {
                    if opt.fix && self.marks.empty.contains(&p) {
                        plan.suggestions.push((
                            p,
                            "keep ';' to avoid changing the condition/body boundary".into(),
                        ));
                    }
                } else if opt.fix && self.marks.empty.contains(&p) {
                    text = "";
                    reason = Some("fix: remove ignored empty statement");
                } else if self.optional(i, opt.fix) {
                    text = "";
                    reason = Some("format: omit optional semicolon");
                }
            } else if opt.migrate {
                if self.marks.structs.contains(&p)
                    && let Kind::Word(name) = &self.tokens[i + 1].kind
                {
                    plan.suggestions.push((p, format!(
                        "struct {name} {{ ... }} -> class {name}(...) adds a constructor; review manually"
                    )));
                }
                if raw == "function" && self.marks.functions.contains(&p) {
                    text = "fn";
                    reason = Some("migrate: function -> fn");
                }
            }
            if let Some(reason) = reason {
                let notes = plan.reasons.entry(p.line).or_default();
                if !notes.contains(&reason) {
                    notes.push(reason);
                }
            }
            if !text.is_empty() {
                out.token(
                    text,
                    &token.kind,
                    self.marks.unary.contains(&p),
                    self.marks.space_before.contains(&p),
                    self.marks.generic_angles.contains(&p),
                );
            }
            i = end + 1;
        }
        plan.text = out.text;
        plan
    }
}

// Count both literal braces and `${` openings. The lexer has already checked
// nesting and emitted each continuation immediately after its closing brace.
fn template_end(tokens: &[Token], start: usize) -> usize {
    let mut depth = 0;
    for (i, t) in tokens.iter().enumerate().skip(start) {
        match t.kind {
            Kind::Template { tail: false, .. } | Kind::Symbol("{") => depth += 1,
            Kind::Symbol("}") => depth -= 1,
            Kind::Template { tail: true, .. } if depth == 0 => return i,
            _ => {}
        }
    }
    unreachable!("lexer checks template termination")
}

// Advance once through UTF-8 using the lexer's scalar column convention.
struct Cursor<'a> {
    text: &'a str,
    pos: Pos,
}
impl<'a> Cursor<'a> {
    fn until(&mut self, goal: Pos) -> &'a str {
        let before = self.text;
        while self.pos != goal {
            let ch = self.text.chars().next().unwrap();
            self.text = &self.text[ch.len_utf8()..];
            if line_break(ch) && !(ch == '\r' && self.text.starts_with('\n')) {
                self.pos.line += 1;
                self.pos.col = 1;
            } else {
                self.pos.col += 1;
            }
        }
        &before[..before.len() - self.text.len()]
    }
}

pub(super) fn line_break(c: char) -> bool {
    matches!(c, '\r' | '\n' | '\u{2028}' | '\u{2029}')
}

#[derive(Default)]
struct Printer<'a> {
    text: String,
    depth: usize,
    prev: Option<&'a str>,
    tight: bool,
    type_close: bool,
    decimal: bool,
}

impl<'a> Printer<'a> {
    fn trivia(&mut self, mut gap: &'a str) {
        while !gap.is_empty() {
            if gap.starts_with("//") || gap.starts_with("/*") {
                let end = if gap.starts_with("//") {
                    gap.find(line_break).unwrap_or(gap.len())
                } else {
                    // The opening '*' cannot also terminate `/*/ ... */`.
                    gap[2..].find("*/").unwrap() + 4
                };
                let comment = &gap[..end];
                self.insert(comment, true);
                self.tight = false;
                self.type_close = false;
                self.decimal = false;
                gap = &gap[end..];
            } else if let Some(rest) = gap.strip_prefix("\r\n") {
                self.text.push_str("\r\n");
                self.prev = None;
                gap = rest;
            } else {
                let c = gap.chars().next().unwrap();
                debug_assert!(c.is_whitespace());
                if line_break(c) {
                    // Removing a blank line's last space or empty statement
                    // between a lone CR and LF would fuse two line endings.
                    if c == '\n' && self.text.ends_with('\r') {
                        self.text.push(' ');
                    }
                    self.text.push(c);
                    self.prev = None;
                }
                gap = &gap[c.len_utf8()..];
            }
        }
    }

    fn insert(&mut self, raw: &'a str, space: bool) {
        if self.prev.is_none() {
            for _ in 0..self.depth {
                self.text.push_str("    ");
            }
        } else if space {
            self.text.push(' ');
        }
        self.text.push_str(raw);
        self.prev = Some(raw);
    }

    fn token(
        &mut self,
        raw: &'a str,
        kind: &Kind,
        unary: bool,
        space_before: bool,
        generic_angle: bool,
    ) {
        if matches!(raw, "}" | ")" | "]") {
            self.depth -= 1;
        }
        let space = match (self.prev.unwrap_or(""), raw) {
            _ if space_before => true,
            // Only parser-recognized brackets bind to a type or constructor.
            _ if generic_angle => false,
            (_, "(" | "[") if self.type_close => false,
            ("{", ";") => true,
            ("{", "}") | (_, ":") => false,
            (_, ".") if self.decimal => true, // `1 .field` must not become `1.field`
            (p, "." | "..") if p.ends_with('.') => true, // keep `1. .field` distinct from `1..field`
            (_, "," | ";" | ")" | "]" | "." | "?." | ".." | "++" | "--") => false,
            ("(" | "[" | "." | "?." | ".." | "...", _) => false,
            ("-", "-") => true,
            _ if self.tight => false,
            (
                "let" | "const" | "if" | "for" | "switch" | "while" | "case" | "return" | "in"
                | "else",
                "(" | "[",
            ) => true,
            (p, "(" | "[")
                if p.ends_with([')', ']', '}', '\'', '"', '`'])
                    || p.chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$')) =>
            {
                false
            }
            _ => true,
        };
        self.insert(raw, space);
        self.tight = unary || (generic_angle && raw == "<");
        self.type_close = generic_angle && raw == ">";
        self.decimal = matches!(kind, Kind::Number(s) if !s.contains(['.', 'e']));
        if matches!(raw, "{" | "(" | "[") {
            self.depth += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_control_boundaries_fail_even_with_identical_terminators() {
        for keyword in ["if", "while"] {
            let src = format!("let n = 1\n{keyword} ([1])[0] == n {{ ; }}\n[0]");
            let a = Parsed::new(&src).unwrap();
            let b = Parsed::new(&src.replace("{ ; }", "{}")).unwrap();
            assert!(!a.equivalent(&b));
        }
    }
}
