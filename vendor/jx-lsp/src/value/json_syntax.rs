//! Shared by the VM and the freestanding Linux reader. The sink receives
//! decoded string fragments, then a key or a text atom. Reject duplicate
//! keys before scanning the corresponding value, even if it is malformed.
pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_DEPTH: usize = 64;
pub(crate) const MAX_VALUES: usize = 262_144;

pub enum Atom {
    Null,
    Bool(bool),
    Text,
    Int(i32),
    Long(i64),
    Number(f64),
}
pub trait Sink {
    fn part(&mut self, text: &str);
    fn key(&mut self) -> bool;
    fn atom(&mut self, value: Atom);
    fn open(&mut self, object: bool);
    fn close(&mut self);
}
type Error = (usize, &'static str);
type Result<T> = core::result::Result<T, Error>;
pub fn read<B: Sink>(input: &str, sink: &mut B) -> Result<()> {
    let mut p = Parser {
        input,
        at: 0,
        sink,
        remaining: MAX_VALUES,
    };
    p.value(0)?;
    p.space();
    if p.at != input.len() {
        return Err(p.error("trailing input"));
    }
    Ok(())
}

struct Parser<'a, B> {
    input: &'a str,
    at: usize,
    sink: &'a mut B,
    remaining: usize,
}

impl<B: Sink> Parser<'_, B> {
    fn error(&self, message: &'static str) -> Error {
        (self.at, message)
    }

    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.at).copied()
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() != Some(byte) {
            return false;
        }
        self.at += 1;
        true
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<()> {
        self.space();
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| self.error("value limit exceeded"))?;
        match self.peek() {
            Some(b'{' | b'[') if depth >= MAX_DEPTH => Err(self.error("nesting limit exceeded")),
            Some(b'{') => self.object(depth + 1),
            Some(b'[') => self.array(depth + 1),
            Some(b'"') => {
                self.string()?;
                self.sink.atom(Atom::Text);
                Ok(())
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b't') => self.keyword("true", Atom::Bool(true)),
            Some(b'f') => self.keyword("false", Atom::Bool(false)),
            Some(b'n') => self.keyword("null", Atom::Null),
            _ => Err(self.error("expected a JSON value")),
        }
    }

    fn keyword(&mut self, word: &str, value: Atom) -> Result<()> {
        if !self.input[self.at..].starts_with(word) {
            return Err(self.error("invalid literal"));
        }
        self.at += word.len();
        self.sink.atom(value);
        Ok(())
    }

    fn array(&mut self, depth: usize) -> Result<()> {
        self.at += 1;
        self.space();
        self.sink.open(false);
        if !self.take(b']') {
            loop {
                self.value(depth)?;
                self.space();
                if self.take(b']') {
                    break;
                }
                if !self.take(b',') {
                    return Err(self.error("expected ',' or ']'"));
                }
            }
        }
        self.sink.close();
        Ok(())
    }

    fn object(&mut self, depth: usize) -> Result<()> {
        self.at += 1;
        self.space();
        self.sink.open(true);
        if !self.take(b'}') {
            loop {
                self.space();
                if self.peek() != Some(b'"') {
                    return Err(self.error("expected a quoted object key"));
                }
                self.string()?;
                if !self.sink.key() {
                    return Err(self.error("duplicate object key"));
                }

                self.space();
                if !self.take(b':') {
                    return Err(self.error("expected ':'"));
                }
                self.value(depth)?;
                self.space();
                if self.take(b'}') {
                    break;
                }
                if !self.take(b',') {
                    return Err(self.error("expected ',' or '}'"));
                }
            }
        }
        self.sink.close();
        Ok(())
    }

    fn digits(&mut self) -> Result<()> {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        if self.at == start {
            return Err(self.error("expected digit"));
        }
        Ok(())
    }

    fn number(&mut self) -> Result<()> {
        let start = self.at;
        self.take(b'-');
        if self.take(b'0') {
            if matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("leading zero"));
            }
        } else {
            self.digits()?;
        }
        let fraction = self.take(b'.');
        if fraction {
            self.digits()?
        }
        let mantissa_end = self.at;
        let exponent = self.take(b'e') || self.take(b'E');
        if exponent {
            if !self.take(b'+') {
                self.take(b'-');
            }
            self.digits()?;
        }
        let token = &self.input[start..self.at];
        if !fraction && !exponent && token != "-0" {
            let n = token
                .parse::<i64>()
                .map_err(|_| self.error("integer outside i64 range"))?;
            self.sink
                .atom(i32::try_from(n).map_or(Atom::Long(n), Atom::Int));
            return Ok(());
        }
        let n = token
            .parse::<f64>()
            .map_err(|_| self.error("invalid number"))?;
        if !n.is_finite()
            || (n == 0.0
                && self.input.as_bytes()[start..mantissa_end]
                    .iter()
                    .any(|b| matches!(b, b'1'..=b'9')))
        {
            return Err(self.error("number outside f64 range"));
        }
        self.sink.atom(Atom::Number(n));
        Ok(())
    }

    fn string(&mut self) -> Result<()> {
        self.at += 1;

        loop {
            // Only ASCII delimiters end a run, so both offsets are UTF-8 boundaries.
            let start = self.at;
            while let Some(b) = self.peek() {
                if matches!(b, 0..=31 | b'"' | b'\\') {
                    break;
                }
                self.at += 1;
            }
            self.sink.part(&self.input[start..self.at]);
            if self.take(b'"') {
                return Ok(());
            }
            if !self.take(b'\\') {
                return Err(self.error(if self.peek().is_none() {
                    "unterminated string"
                } else {
                    "unescaped control character"
                }));
            }
            let escape = self.peek().ok_or_else(|| self.error("incomplete escape"))?;
            self.at += 1;
            let c = match escape {
                b'"' | b'\\' | b'/' => char::from(escape),
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => self.unicode()?,
                _ => return Err(self.error("invalid escape")),
            };
            self.sink.part(c.encode_utf8(&mut [0; 4]));
        }
    }

    fn hex4(&mut self) -> Result<u32> {
        let mut n = 0;
        for _ in 0..4 {
            let digit = self
                .peek()
                .and_then(|b| char::from(b).to_digit(16))
                .ok_or_else(|| self.error("expected four hexadecimal digits"))?;
            self.at += 1;
            n = n * 16 + digit;
        }
        Ok(n)
    }

    fn unicode(&mut self) -> Result<char> {
        let mut n = self.hex4()?;
        if (0xd800..=0xdbff).contains(&n) {
            if !self.take(b'\\') || !self.take(b'u') {
                return Err(self.error("missing low surrogate"));
            }
            let low = self.hex4()?;
            if !(0xdc00..=0xdfff).contains(&low) {
                return Err(self.error("invalid low surrogate"));
            }
            n = 0x10000 + ((n - 0xd800) << 10) + (low - 0xdc00);
        }
        char::from_u32(n).ok_or_else(|| self.error("unpaired low surrogate"))
    }
}
