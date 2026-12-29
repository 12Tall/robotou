use std::fmt;
use std::iter::Peekable;
use std::str::Chars;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

impl fmt::Display for Pos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.col)
    }
}

#[derive(Debug)]
pub struct Error {
    pub pos: Pos,
    pub message: String,
    pub incomplete: bool,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Pos {
    pub fn error(self, message: impl Into<String>) -> Error {
        Error {
            pos: self,
            message: message.into(),
            incomplete: false,
        }
    }
}

#[derive(Debug, PartialEq, Hash)]
pub enum Kind {
    Word(String),
    Number(String), // Decimal text, with separators removed.
    RadixInt(u32),  // Unsigned bit pattern, also used in fixed array lengths.
    Text(String),
    Template { text: String, tail: bool },
    Symbol(&'static str),
    End,
}

#[derive(Debug)]
pub struct Token {
    pub kind: Kind,
    pub pos: Pos,
    // For statement boundaries, a line break inside a token doesn't count.
    pub end_line: usize,
    pub end_col: usize, // Exclusive, for detecting adjacent tokens.
}

struct Lexer<'a> {
    chars: Peekable<Chars<'a>>,
    pos: Pos,
}

fn is_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

impl Lexer<'_> {
    fn bump(&mut self) -> Option<char> {
        let c = self.chars.next()?;
        // Count CRLF once, at the LF.
        if is_line_break(c) && !(c == '\r' && self.chars.peek() == Some(&'\n')) {
            self.pos.line += 1;
            self.pos.col = 1;
        } else {
            self.pos.col += 1;
        }
        Some(c)
    }

    fn take(&mut self, expected: char) -> bool {
        if self.chars.peek() == Some(&expected) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn digits(&mut self, text: &mut String, radix: u32, mut has_digit: bool) -> Result<bool> {
        loop {
            match self.chars.peek().copied() {
                Some(c) if c.is_digit(radix) => {
                    has_digit = true;
                    text.push(self.bump().unwrap());
                }
                Some('_') => {
                    let pos = self.pos;
                    self.bump();
                    if !has_digit || !self.chars.peek().is_some_and(|c| c.is_digit(radix)) {
                        return Err(pos.error("numeric separator must be between digits"));
                    }
                }
                _ => return Ok(has_digit),
            }
        }
    }

    fn number(&mut self, first: char, start: Pos) -> Result<Kind> {
        let radix = match (first, self.chars.peek().copied()) {
            ('0', Some('b' | 'B')) => 2,
            ('0', Some('o' | 'O')) => 8,
            ('0', Some('x' | 'X')) => 16,
            _ => 10,
        };
        if radix != 10 {
            self.bump(); // Prefix letter.
            let mut digits = String::new();
            let has_digit = self.digits(&mut digits, radix, false)?;
            if let Some(&c) = self.chars.peek()
                && (c.is_alphanumeric() || c == '$')
            {
                return Err(self.pos.error(format!(
                    "invalid digit {c:?} in base-{radix} integer literal"
                )));
            }
            if !has_digit {
                return Err(start.error(format!("expected digits after base-{radix} prefix")));
            }
            return u32::from_str_radix(&digits, radix)
                .map(Kind::RadixInt)
                .map_err(|_| start.error("integer literal outside unsigned 32-bit range"));
        }

        let mut text = first.to_string();
        self.digits(&mut text, 10, true)?;
        if self.chars.peek() == Some(&'.') && self.chars.clone().nth(1) != Some('.') {
            self.bump();
            text.push('.');
            self.digits(&mut text, 10, false)?;
        }
        if self.take('e') || self.take('E') {
            text.push('e');
            if self.take('-') {
                text.push('-');
            } else {
                self.take('+');
            }
            if !self.digits(&mut text, 10, false)? {
                return Err(start.error("invalid number: expected exponent digits"));
            }
        }
        Ok(Kind::Number(text))
    }

    fn string(&mut self, quote: char, start: Pos) -> Result<Kind> {
        let mut text = String::new();
        while let Some(c) = self.bump() {
            match c {
                c if c == quote => return Ok(Kind::Text(text)),
                '\n' | '\r' => break,
                '\\' => text.push(match self.bump() {
                    Some('n') => '\n',
                    Some('t') => '\t',
                    Some('r') => '\r',
                    Some(c @ ('\\' | '\'' | '"')) => c,
                    _ => return Err(start.error("invalid string escape")),
                }),
                _ => text.push(c),
            }
        }
        Err(start.error("unterminated string"))
    }

    // Called just after the opening backtick or a closing interpolation brace.
    fn template_part(&mut self, pos: Pos) -> Result<Token> {
        let mut text = String::new();
        let tail = loop {
            match self.bump() {
                Some('`') => break true,
                Some('$') if self.take('{') => break false,
                Some('\\') => match self.bump() {
                    Some('n') => text.push('\n'),
                    Some('r') => text.push('\r'),
                    Some('t') => text.push('\t'),
                    Some(c @ ('\\' | '`' | '$' | '\'' | '"')) => text.push(c),
                    Some(_) => return Err(pos.error("invalid template escape")),
                    None => return Err(Self::unfinished_template(pos)),
                },
                Some(c) => text.push(c),
                None => return Err(Self::unfinished_template(pos)),
            }
        };
        Ok(Token {
            kind: Kind::Template { text, tail },
            pos,
            end_line: self.pos.line,
            end_col: self.pos.col,
        })
    }

    fn unfinished_template(pos: Pos) -> Error {
        Error {
            incomplete: true,
            ..pos.error("unterminated template literal")
        }
    }

    fn token<const EDITOR: bool>(&mut self) -> Result<Token> {
        loop {
            let pos = self.pos;
            let Some(c) = self.bump() else {
                return Ok(Token {
                    kind: Kind::End,
                    pos,
                    end_line: pos.line,
                    end_col: pos.col,
                });
            };
            let kind = match c {
                c if c.is_whitespace() => continue,
                '/' if self.take('/') => {
                    while self.bump().is_some_and(|c| !is_line_break(c)) {}
                    if !EDITOR {
                        continue;
                    }
                    Kind::Symbol("//")
                }
                '/' if self.take('*') => {
                    loop {
                        match self.bump() {
                            Some('*') if self.take('/') => break,
                            None if EDITOR => break,
                            None => {
                                return Err(Error {
                                    incomplete: true,
                                    ..pos.error("unterminated block comment")
                                });
                            }
                            _ => {}
                        }
                    }
                    if !EDITOR {
                        continue;
                    }
                    Kind::Symbol("/*")
                }
                '\'' | '"' => self.string(c, pos)?,
                '`' => return self.template_part(pos),
                '0'..='9' => self.number(c, pos)?,
                c if c.is_alphabetic() || c == '_' || c == '$' => {
                    let mut name = c.to_string();
                    while self
                        .chars
                        .peek()
                        .is_some_and(|&c| c.is_alphanumeric() || c == '_' || c == '$')
                    {
                        name.push(self.bump().unwrap());
                    }
                    Kind::Word(name)
                }
                _ => Kind::Symbol(match c {
                    '(' => "(",
                    ')' => ")",
                    '{' => "{",
                    '}' => "}",
                    '[' => "[",
                    ']' => "]",
                    ';' => ";",
                    ',' => ",",
                    ':' => ":",
                    '?' if self.take('?') => {
                        if self.take('=') {
                            "??="
                        } else {
                            "??"
                        }
                    }
                    '&' if self.take('&') => {
                        if self.take('=') {
                            "&&="
                        } else {
                            "&&"
                        }
                    }
                    '|' if self.take('|') => {
                        if self.take('=') {
                            "||="
                        } else {
                            "||"
                        }
                    }
                    '?' if self.take('.') => "?.",
                    '?' => "?",
                    '.' if self.take('.') => {
                        if self.take('.') {
                            "..."
                        } else {
                            ".."
                        }
                    }
                    '.' => ".",
                    '+' if self.take('+') => "++",
                    '-' if self.take('-') => "--",
                    '+' if self.take('=') => "+=",
                    '-' if self.take('=') => "-=",
                    '*' if self.take('=') => "*=",
                    '/' if self.take('=') => "/=",
                    '%' if self.take('=') => "%=",
                    '+' => "+",
                    '-' => "-",
                    '*' => "*",
                    '/' => "/",
                    '%' => "%",
                    '&' if self.take('=') => "&=",
                    '|' if self.take('=') => "|=",
                    '^' if self.take('=') => "^=",
                    '&' => "&",
                    '|' => "|",
                    '^' => "^",
                    '~' => "~",
                    '>' if self.take('>') => {
                        if self.take('>') {
                            if self.take('=') { ">>>=" } else { ">>>" }
                        } else if self.take('=') {
                            ">>="
                        } else {
                            ">>"
                        }
                    }
                    '>' if self.take('=') => ">=",
                    '>' => ">",
                    '<' if self.take('<') => {
                        if self.take('=') {
                            "<<="
                        } else {
                            "<<"
                        }
                    }
                    '<' if self.take('=') => "<=",
                    '<' => "<",
                    '=' if self.take('>') => "=>",
                    '=' if self.take('=') => "==",
                    '!' if self.take('=') => "!=",
                    '=' => "=",
                    '!' => "!",
                    _ => return Err(pos.error(format!("unexpected character {c:?}"))),
                }),
            };
            return Ok(Token {
                kind,
                pos,
                end_line: self.pos.line,
                end_col: self.pos.col,
            });
        }
    }
}

pub fn lex(source: &str) -> Result<Vec<Token>> {
    lex_with_migration(source, None)
}

// Only the formatter opts in. Record operator positions, not text matches:
// strings and template text are data, but ${...} contains ordinary code.
pub(crate) fn lex_with_migration(
    source: &str,
    legacy: Option<&mut Vec<Pos>>,
) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    lex_into::<false>(source, legacy, &mut tokens)?;
    Ok(tokens)
}

// Only the editor receives comment delimiters as symbols. Preserve the
// successful prefix even when the user has not finished typing a literal.
pub(crate) fn editor_tokens(source: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let _ = lex_into::<true>(source, None, &mut tokens);
    tokens
}

fn lex_into<const EDITOR: bool>(
    source: &str,
    mut legacy: Option<&mut Vec<Pos>>,
    tokens: &mut Vec<Token>,
) -> Result<()> {
    let mut lexer = Lexer {
        chars: source.chars().peekable(),
        pos: Pos { line: 1, col: 1 },
    };
    // Count braces in the token stream, not raw text: strings, comments and
    // nested templates can each contain braces of their own.
    let mut interpolations: Vec<(Pos, usize)> = Vec::new();
    loop {
        let mut tok = lexer.token::<EDITOR>()?;
        if let Kind::Symbol(op @ ("==" | "!=")) = tok.kind
            && !EDITOR
            && lexer.take('=')
        {
            let Some(positions) = &mut legacy else {
                return Err(tok
                    .pos
                    .error(format!("unsupported operator '{op}='; use '{op}'")));
            };
            positions.push(tok.pos);
            tok.end_col += 1;
        }
        match (&tok.kind, interpolations.last_mut()) {
            (Kind::Template { tail: false, .. }, _) => interpolations.push((tok.pos, 0)),
            (Kind::Symbol("{"), Some((_, depth))) => *depth += 1,
            (Kind::Symbol("}"), Some((_, 0))) => {
                tokens.push(tok);
                interpolations.pop();
                let part = lexer.template_part(lexer.pos)?;
                if matches!(part.kind, Kind::Template { tail: false, .. }) {
                    interpolations.push((part.pos, 0));
                }
                tokens.push(part);
                continue;
            }
            (Kind::Symbol("}"), Some((_, depth))) => *depth -= 1,
            (Kind::End, Some((pos, _))) => return Err(Lexer::unfinished_template(*pos)),
            (Kind::End, None) => {
                tokens.push(tok);
                return Ok(());
            }
            _ => {}
        }
        tokens.push(tok);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitwise_symbols_use_longest_match() {
        let tokens = lex("&= & |= | ^= ^ ~ <<= << <= < >>>= >>> >>= >> >= > >>>>= <<<=").unwrap();
        let symbols: Vec<_> = tokens
            .iter()
            .filter_map(|token| match token.kind {
                Kind::Symbol(op) => Some(op),
                Kind::End => None,
                _ => panic!("unexpected token: {token:?}"),
            })
            .collect();
        assert_eq!(
            symbols,
            [
                "&=", "&", "|=", "|", "^=", "^", "~", "<<=", "<<", "<=", "<", ">>>=", ">>>", ">>=",
                ">>", ">=", ">", ">>>", ">=", "<<", "<="
            ]
        );
    }

    #[test]
    fn arrow_is_a_single_symbol() {
        let tokens = lex("=> = > ==> !=> =>=").unwrap();
        let symbols: Vec<_> = tokens[..tokens.len() - 1]
            .iter()
            .map(|token| match token.kind {
                Kind::Symbol(op) => op,
                _ => panic!("unexpected token: {token:?}"),
            })
            .collect();
        assert_eq!(symbols, ["=>", "=", ">", "==", ">", "!=", ">", "=>", "="]);
    }

    #[test]
    fn range_dots_do_not_become_decimal_points() {
        let tokens =
            lex("1. 1..3 1..name 1.5..3 start..end 0x1..3 obj.method() ...Engine").unwrap();
        let kinds: Vec<_> = tokens.into_iter().map(|token| token.kind).collect();
        use Kind::{End, Number, RadixInt, Symbol, Word};
        assert_eq!(
            kinds,
            [
                Number("1.".into()),
                Number("1".into()),
                Symbol(".."),
                Number("3".into()),
                Number("1".into()),
                Symbol(".."),
                Word("name".into()),
                Number("1.5".into()),
                Symbol(".."),
                Number("3".into()),
                Word("start".into()),
                Symbol(".."),
                Word("end".into()),
                RadixInt(1),
                Symbol(".."),
                Number("3".into()),
                Word("obj".into()),
                Symbol("."),
                Word("method".into()),
                Symbol("("),
                Symbol(")"),
                Symbol("..."),
                Word("Engine".into()),
                End,
            ]
        );
    }

    #[test]
    fn malformed_numbers_report_the_offending_position() {
        for (source, col, message) in [
            ("  1__0", 4, "numeric separator"),
            ("  0b102", 7, "invalid digit '2' in base-2"),
            ("  0o", 3, "expected digits"),
            ("  0x1_0000_0000", 3, "unsigned 32-bit range"),
            ("  1e+", 3, "expected exponent digits"),
        ] {
            let error = lex(source).unwrap_err();
            assert_eq!((error.pos.line, error.pos.col), (1, col), "{source}");
            assert!(error.message.contains(message), "{source}: {error:?}");
            assert!(!error.incomplete, "{source}");
        }
    }
}

#[cfg(test)]
mod bootstrap_tests;
