//! Parse a bounded scalar pattern. Sequences and alternatives stay flat so
//! only explicitly nested groups consume the parser's call stack.
use super::alloc::{boxed::Box, format, rc::Rc, string::String, vec::Vec};
use super::{MAX_GROUPS, Result};

const MAX_PATTERN: usize = 4096;
const MAX_DEPTH: usize = 32;
const MAX_REPEAT: usize = 1000;

#[derive(Debug, Clone, Copy)]
pub(super) enum Part {
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

pub(super) fn word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

impl Part {
    fn matches(self, ch: char) -> bool {
        match self {
            Self::Range(lo, hi) => (lo..=hi).contains(&ch),
            Self::Digit(yes) => ch.is_ascii_digit() == yes,
            Self::Word(yes) => word(ch) == yes,
            Self::Space(yes) => ch.is_whitespace() == yes,
        }
    }

    fn literal(ch: char) -> Self {
        Self::Range(ch, ch)
    }
}

#[derive(Clone, Debug)]
pub(super) enum Atom {
    Any,
    One(Part),
    Class(bool, Rc<[Part]>),
}

impl Atom {
    pub(super) fn matches(&self, ch: char) -> bool {
        match self {
            Self::Any => !matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}'),
            Self::One(p) => p.matches(ch),
            Self::Class(neg, parts) => parts.iter().any(|p| p.matches(ch)) != *neg,
        }
    }

    pub(super) fn cost(&self) -> usize {
        match self {
            Self::Class(_, parts) => parts.len(),
            _ => 1,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Assert {
    Start,
    End,
    Boundary(bool),
}

pub(super) enum Expr {
    Consume(Atom),
    Check(Assert),
    Sequence(Vec<Expr>),
    Either(Vec<Expr>),
    Capture(usize, Box<Expr>),
    Repeat {
        body: Box<Expr>,
        min: usize,
        max: Option<usize>,
        lazy: bool,
    },
}

struct Parser {
    chars: Vec<char>,
    at: usize,
    groups: usize,
}

pub(super) fn parse(pattern: &str) -> Result<(Expr, usize)> {
    let chars: Vec<_> = pattern.chars().take(MAX_PATTERN + 1).collect();
    if chars.len() > MAX_PATTERN {
        return Err("regex pattern exceeds 4096 scalars".into());
    }
    let mut p = Parser {
        chars,
        at: 0,
        groups: 0,
    };
    let expr = p.expression(0)?;
    if p.peek().is_some() {
        return Err(p.error("unmatched ')'"));
    }
    Ok((expr, p.groups))
}

impl Parser {
    fn error(&self, reason: &str) -> String {
        format!("invalid regex at scalar {}: {reason}", self.at)
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn eat(&mut self, ch: char) -> bool {
        if self.peek() != Some(ch) {
            return false;
        }
        self.at += 1;
        true
    }

    fn next(&mut self) -> Result<char> {
        let ch = self.peek().ok_or_else(|| self.error("unexpected end"))?;
        self.at += 1;
        Ok(ch)
    }

    fn expression(&mut self, depth: usize) -> Result<Expr> {
        let mut choices = Vec::new();
        loop {
            let mut terms = Vec::new();
            while !matches!(self.peek(), None | Some(')' | '|')) {
                let atom = self.atom(depth)?;
                terms.push(self.quantify(atom)?);
            }
            choices.push(Expr::Sequence(terms));
            if !self.eat('|') {
                return Ok(Expr::Either(choices));
            }
        }
    }

    fn atom(&mut self, depth: usize) -> Result<Expr> {
        let at = self.at;
        let invalid = |reason: &str| format!("invalid regex at scalar {at}: {reason}");
        Ok(match self.next()? {
            '(' => {
                if depth == MAX_DEPTH {
                    return Err(invalid("group nesting exceeds 32"));
                }
                let capture = !self.eat('?');
                let id = if capture {
                    self.groups += 1;
                    if self.groups > MAX_GROUPS {
                        return Err(invalid("more than 16 captures"));
                    }
                    self.groups
                } else if self.eat(':') {
                    0
                } else {
                    return Err(self.error("unsupported group prefix"));
                };
                let expr = self.expression(depth + 1)?;
                if !self.eat(')') {
                    return Err(self.error("unclosed group"));
                }
                if capture {
                    Expr::Capture(id, Box::new(expr))
                } else {
                    expr
                }
            }
            '.' => Expr::Consume(Atom::Any),
            '^' => Expr::Check(Assert::Start),
            '$' => Expr::Check(Assert::End),
            '[' => Expr::Consume(self.class()?),
            '\\' if self.eat('b') => Expr::Check(Assert::Boundary(true)),
            '\\' if self.eat('B') => Expr::Check(Assert::Boundary(false)),
            '\\' => Expr::Consume(Atom::One(self.escape()?)),
            '*' | '+' | '?' | '{' => return Err(invalid("quantifier without atom")),
            ']' | '}' => return Err(invalid("unmatched delimiter")),
            ch => Expr::Consume(Atom::One(Part::literal(ch))),
        })
    }

    fn escape(&mut self) -> Result<Part> {
        let Some(ch) = self.peek() else {
            return Err(self.error("trailing escape"));
        };
        let part = match ch {
            'd' | 'D' => Part::Digit(ch == 'd'),
            'w' | 'W' => Part::Word(ch == 'w'),
            's' | 'S' => Part::Space(ch == 's'),
            'n' => Part::literal('\n'),
            'r' => Part::literal('\r'),
            't' => Part::literal('\t'),
            c if c.is_ascii_punctuation() => Part::literal(c),
            _ => return Err(self.error("unsupported escape")),
        };
        self.at += 1;
        Ok(part)
    }

    fn class_part(&mut self) -> Result<Part> {
        if self.eat('\\') {
            self.escape()
        } else {
            Ok(Part::literal(self.next()?))
        }
    }

    fn class(&mut self) -> Result<Atom> {
        let negated = self.eat('^');
        let mut parts = Vec::new();
        while !self.eat(']') {
            if self.peek().is_none() {
                return Err(self.error("unclosed character class"));
            }
            let a = self.class_part()?;
            if self.peek() == Some('-') && self.chars.get(self.at + 1) != Some(&']') {
                self.at += 1;
                let (Part::Range(lo, _), Part::Range(hi, _)) = (a, self.class_part()?) else {
                    return Err(self.error("range endpoints must be literals"));
                };
                if lo > hi {
                    return Err(self.error("reversed character range"));
                }
                parts.push(Part::Range(lo, hi));
            } else {
                parts.push(a);
            }
        }
        if parts.is_empty() {
            return Err(self.error("empty character class"));
        }
        Ok(Atom::Class(negated, parts.into()))
    }

    fn count(&mut self) -> Result<usize> {
        let start = self.at;
        let mut n = 0;
        while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
            n = n * 10 + d as usize;
            if n > MAX_REPEAT {
                return Err(self.error("repeat count exceeds 1000"));
            }
            self.at += 1;
        }
        if start == self.at {
            return Err(self.error("expected repeat count"));
        }
        Ok(n)
    }

    fn quantify(&mut self, atom: Expr) -> Result<Expr> {
        let (min, max) = if self.eat('*') {
            (0, None)
        } else if self.eat('+') {
            (1, None)
        } else if self.eat('?') {
            (0, Some(1))
        } else if self.eat('{') {
            let min = self.count()?;
            let max = if !self.eat(',') {
                Some(min)
            } else if self.peek() == Some('}') {
                None
            } else {
                Some(self.count()?)
            };
            if !self.eat('}') || max.is_some_and(|n| n < min) {
                return Err(self.error("invalid repeat bounds"));
            }
            (min, max)
        } else {
            return Ok(atom);
        };
        if matches!(atom, Expr::Check(_)) {
            return Err(self.error("cannot quantify an assertion"));
        }
        Ok(Expr::Repeat {
            body: Box::new(atom),
            min,
            max,
            lazy: self.eat('?'),
        })
    }
}
