//! Compile a local proto3 schema into an ordinary typed JX module.
//! No schema text is interpreted at runtime. Only validated identifiers and
//! parsed field numbers are interpolated into the generated declarations.
mod generate;

use crate::lexer::{self, Kind, Pos, Result, Token};
use crate::stdlib::Builtin;
use crate::syntax::{Program, parse};
use std::collections::HashSet;

const MAX_FIELD: u32 = (1 << 29) - 1;

#[derive(Clone, Copy, PartialEq)]
enum Scalar {
    Int32,
    Int64,
    Uint32,
    Sint32,
    Sint64,
    Fixed32,
    Sfixed32,
    Sfixed64,
    Bool,
    String,
    Bytes,
}

impl Scalar {
    fn parse(name: &str, pos: Pos) -> Result<Self> {
        Ok(match name {
            "int32" => Self::Int32,
            "int64" => Self::Int64,
            "uint32" => Self::Uint32,
            "sint32" => Self::Sint32,
            "sint64" => Self::Sint64,
            "fixed32" => Self::Fixed32,
            "sfixed32" => Self::Sfixed32,
            "sfixed64" => Self::Sfixed64,
            "bool" => Self::Bool,
            "string" => Self::String,
            "bytes" => Self::Bytes,
            _ => return Err(pos.error(format!("unsupported protobuf field type '{name}'"))),
        })
    }
}

struct Field {
    name: String,
    number: u32,
    scalar: Scalar,
    repeated: bool,
    pos: Pos,
}

struct Message {
    name: String,
    fields: Vec<Field>,
    pos: Pos,
    reserved: Vec<std::ops::RangeInclusive<u32>>,
    reserved_names: HashSet<String>,
}

struct Schema<'a> {
    tokens: &'a [Token],
    index: usize,
}

impl Schema<'_> {
    fn peek(&self) -> &Token {
        &self.tokens[self.index]
    }

    fn take(&mut self, word: &str) -> bool {
        let yes = match &self.peek().kind {
            Kind::Word(s) => s == word,
            Kind::Symbol(s) => *s == word,
            _ => false,
        };
        self.index += usize::from(yes);
        yes
    }

    fn expect(&mut self, word: &str) -> Result<()> {
        if self.take(word) {
            Ok(())
        } else {
            Err(self
                .peek()
                .pos
                .error(format!("expected '{word}' in protobuf schema")))
        }
    }

    fn ident(&mut self) -> Result<String> {
        let token = self.peek();
        if let Kind::Word(name) = &token.kind
            && name.len() <= 128
            && name.as_bytes()[0].is_ascii_alphabetic()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            let name = name.clone();
            self.index += 1;
            return Ok(name);
        }
        Err(token
            .pos
            .error("expected protobuf identifier (up to 128 ASCII characters)"))
    }

    fn number(&mut self) -> Result<u32> {
        let token = self.peek();
        if let Kind::Number(s) = &token.kind
            && !s.starts_with('0')
            && token.end_col - token.pos.col == s.len()
            && let Ok(n @ 1..=MAX_FIELD) = s.parse()
        {
            self.index += 1;
            return Ok(n);
        }
        Err(token
            .pos
            .error("expected decimal protobuf field number in 1..536870911"))
    }

    fn message(&mut self, symbols: &mut HashSet<String>) -> Result<Message> {
        let pos = self.peek().pos;
        let name = self.ident()?;
        for symbol in [
            name.clone(),
            format!("encode{name}"),
            format!("decode{name}"),
        ] {
            if !symbols.insert(symbol) {
                return Err(pos.error("duplicate protobuf message or codec name"));
            }
        }
        if parse(&format!("class {name}() {{}}")).is_err() {
            return Err(pos.error("protobuf message name conflicts with JX syntax"));
        }
        self.expect("{")?;
        let mut fields = Vec::new();
        let mut names = HashSet::new();
        let mut numbers = HashSet::new();
        let mut reserved = Vec::new();
        let mut reserved_names = HashSet::new();
        while !self.take("}") {
            if self.take(";") {
                continue;
            }
            if self.take("reserved") {
                let strings = matches!(self.peek().kind, Kind::Text(_));
                loop {
                    if strings {
                        let Kind::Text(name) = &self.peek().kind else {
                            return Err(self.peek().pos.error("expected reserved field name"));
                        };
                        reserved_names.insert(name.clone());
                        self.index += 1;
                    } else {
                        let lo = self.number()?;
                        let hi = if !self.take("to") {
                            lo
                        } else if self.take("max") {
                            MAX_FIELD
                        } else {
                            self.number()?
                        };
                        if hi < lo {
                            return Err(self.peek().pos.error("invalid reserved range"));
                        }
                        reserved.push(lo..=hi);
                    }
                    if !self.take(",") {
                        break;
                    }
                }
                self.expect(";")?;
                continue;
            }
            let pos = self.peek().pos;
            if fields.len() == 64 {
                return Err(pos.error("protobuf message exceeds 64 fields"));
            }
            let repeated = self.take("repeated");
            let scalar = Scalar::parse(&self.ident()?, pos)?;
            if repeated && scalar == Scalar::Bytes {
                return Err(pos.error("repeated bytes is unsupported"));
            }
            let name = self.ident()?;
            if name == "unknownFields" || parse(&format!("class $Test({name}: i32) {{}}")).is_err()
            {
                return Err(
                    pos.error("protobuf field name conflicts with JX syntax or unknownFields")
                );
            }
            self.expect("=")?;
            let number = self.number()?;
            if (19000..=19999).contains(&number) {
                return Err(pos.error("protobuf field numbers 19000..19999 are reserved"));
            }
            if !names.insert(name.clone()) || !numbers.insert(number) {
                return Err(pos.error("duplicate protobuf field name or number"));
            }
            self.expect(";")?;
            fields.push(Field {
                name,
                number,
                scalar,
                repeated,
                pos,
            });
        }
        for field in &fields {
            if reserved_names.contains(&field.name)
                || reserved.iter().any(|range| range.contains(&field.number))
            {
                return Err(field
                    .pos
                    .error("protobuf field uses a reserved name or number"));
            }
        }
        reserved.sort_by_key(|range| *range.start());
        if reserved
            .windows(2)
            .any(|pair| pair[0].end() >= pair[1].start())
        {
            return Err(pos.error("overlapping protobuf reserved ranges"));
        }
        Ok(Message {
            name,
            fields,
            pos,
            reserved,
            reserved_names,
        })
    }

    fn messages(&mut self) -> Result<(String, Vec<Message>)> {
        self.expect("syntax")?;
        self.expect("=")?;
        if !matches!(&self.peek().kind, Kind::Text(s) if s=="proto3") {
            return Err(self.peek().pos.error("only proto3 syntax is supported"));
        }
        self.index += 1;
        self.expect(";")?;
        let mut package = String::new();
        if self.take("package") {
            package = self.ident()?;
            while self.take(".") {
                package.push('.');
                package.push_str(&self.ident()?);
            }
            self.expect(";")?;
        }
        let mut messages = Vec::new();
        let mut symbols = HashSet::new();
        while self.peek().kind != Kind::End {
            if self.take(";") {
                continue;
            }
            if messages.len() == 32 {
                return Err(self.peek().pos.error("protobuf schema exceeds 32 messages"));
            }
            self.expect("message")?;
            messages.push(self.message(&mut symbols)?);
        }
        Ok((package, messages))
    }
}

fn schema(text: &str) -> Result<(String, Vec<Message>)> {
    if text.len() > 65536 {
        return Err(Pos { line: 1, col: 1 }.error("protobuf schema exceeds 65536 bytes"));
    }
    let tokens = lexer::lex(text)?;
    Schema {
        tokens: &tokens,
        index: 0,
    }
    .messages()
}

pub(super) fn compile(text: &str) -> Result<(Program, &'static [Builtin])> {
    let (_, messages) = schema(text)?;
    let strings = messages
        .iter()
        .flat_map(|m| &m.fields)
        .any(|f| f.scalar == Scalar::String);
    let mut source = String::new();
    if strings {
        source.push_str("import {isValidUtf8 as $validUtf8} from 'std.bytes'\n");
        source.push_str(include_str!("proto/text.jx"));
    }
    source.push_str(include_str!("proto/wire.jx"));
    for message in messages {
        message.emit(&mut source);
    }
    let builtins: &'static [Builtin] = if strings {
        &[Builtin::ByteLength, Builtin::ByteAt, Builtin::Utf8Char]
    } else {
        &[]
    };
    Ok((parse(&source)?, builtins))
}
