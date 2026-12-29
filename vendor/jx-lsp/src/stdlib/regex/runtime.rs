//! One parser and search path for the VM, JXB1 and freestanding ELF.
extern crate alloc;
use self::alloc::{format, string::String, vec::Vec};
#[path = "engine.rs"]
mod engine;
#[path = "syntax.rs"]
mod syntax;
pub use engine::Program;
use engine::Search;

pub(crate) trait Sink {
    type Value: Clone;
    fn text(value: &Self::Value) -> Option<&str>;
    fn pattern(value: &Self::Value) -> Option<&Program>;
    fn compiled(&mut self, program: Program) -> Self::Value;
    fn int(n: i32) -> Self::Value;
    fn null() -> Self::Value;
    fn boolean(&mut self, value: bool) -> Self::Value;
    fn string(&mut self, s: &str) -> Self::Value;
    fn array(
        &mut self,
        values: impl IntoIterator<Item = Self::Value, IntoIter: ExactSizeIterator>,
    ) -> Self::Value;
    fn record(&mut self, fields: [(&'static str, Self::Value); 5]) -> Self::Value;
}

type Result<T> = core::result::Result<T, String>;
const MAX_GROUPS: usize = 16;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_MATCHES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Compile,
    Test,
    Find,
    FindAll,
    Replace,
    ReplaceAll,
}

impl Op {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Compile => "compile",
            Self::Test => "test",
            Self::Find => "find",
            Self::FindAll => "findAll",
            Self::Replace => "replace",
            Self::ReplaceAll => "replaceAll",
        }
    }

    pub(crate) fn run<S: Sink>(self, args: &[S::Value], sink: &mut S) -> Result<S::Value> {
        if self == Self::Compile {
            let Some(pattern) = S::text(&args[0]) else {
                return Err("compile expects a string pattern".into());
            };
            return Ok(sink.compiled(Program::compile(pattern)?));
        }
        let compiled;
        let program = if let Some(p) = S::pattern(&args[0]) {
            p
        } else if let Some(pattern) = S::text(&args[0]) {
            compiled = Program::compile(pattern)?;
            &compiled
        } else {
            return Err(format!("{} expects a regex or string pattern", self.name()));
        };
        let Some(text) = S::text(&args[1]) else {
            return Err(format!("{} expects a string input", self.name()));
        };
        if text.len() > MAX_BYTES {
            return Err("regex input exceeds 1048576 bytes".into());
        }
        let mut search = Search::new(program, text.chars().collect())?;
        if self == Self::Test {
            return Ok(sink.boolean(search.next()?.is_some()));
        }
        let mut offsets: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
        offsets.push(text.len());
        if matches!(self, Self::Replace | Self::ReplaceAll) {
            let Some(template) = S::text(&args[2]) else {
                return Err(format!("{} expects a string replacement", self.name()));
            };
            let pieces = template_parts(template, program.groups)?;
            let value = substitute(text, &offsets, search, &pieces, self == Self::ReplaceAll)?;
            return Ok(sink.string(&value));
        }
        let mut matches = Vec::new();
        let mut bytes = 0;
        while let Some(hit) = search.next()? {
            if matches.len() == MAX_MATCHES {
                return Err("regex match count exceeds 4096".into());
            }
            let mut groups = Vec::new();
            let mut spans = Vec::new();
            for i in 0..=program.groups {
                if let Some((start, end)) = hit.span(i) {
                    let part = &text[offsets[start]..offsets[end]];
                    bytes += part.len();
                    check_output(bytes)?;
                    groups.push(sink.string(part));
                    spans.push(sink.array([S::int(start as i32), S::int(end as i32)]));
                } else {
                    groups.push(S::null());
                    spans.push(S::null());
                }
            }
            let text = groups[0].clone();
            let groups = sink.array(groups);
            let spans = sink.array(spans);
            let result = sink.record([
                ("start", S::int(hit.start as i32)),
                ("end", S::int(hit.end as i32)),
                ("text", text),
                ("groups", groups),
                ("spans", spans),
            ]);
            if self == Self::Find {
                return Ok(result);
            }
            matches.push(result);
        }
        Ok(if self == Self::Find {
            S::null()
        } else {
            sink.array(matches)
        })
    }
}

fn check_output(bytes: usize) -> Result<()> {
    if bytes > MAX_BYTES {
        return Err("regex output exceeds 1048576 bytes".into());
    }
    Ok(())
}

enum Piece<'a> {
    Literal(&'a str),
    Group(usize),
}

// Check the entire replacement before searching, even on a miss.
fn template_parts(mut text: &str, groups: usize) -> Result<Vec<Piece<'_>>> {
    if text.len() > 4096 {
        return Err("regex replacement exceeds 4096 bytes".into());
    }
    let mut pieces = Vec::new();
    while let Some((prefix, rest)) = text.split_once('$') {
        if !prefix.is_empty() {
            pieces.push(Piece::Literal(prefix));
        }
        match rest.as_bytes().first() {
            Some(b'$') => pieces.push(Piece::Literal("$")),
            Some(b'&') => pieces.push(Piece::Group(0)),
            Some(b'0'..=b'9') => {
                let n = rest.bytes().take_while(u8::is_ascii_digit).count();
                let id = rest[..n]
                    .parse::<usize>()
                    .ok()
                    .filter(|&id| id <= groups)
                    .ok_or("invalid regex replacement group")?;
                pieces.push(Piece::Group(id));
                text = &rest[n..];
                continue;
            }
            _ => return Err("invalid regex replacement, use $$ for a literal dollar".into()),
        }
        text = &rest[1..];
    }
    if !text.is_empty() {
        pieces.push(Piece::Literal(text));
    }
    Ok(pieces)
}

fn substitute(
    text: &str,
    offsets: &[usize],
    mut search: Search<'_>,
    pieces: &[Piece<'_>],
    all: bool,
) -> Result<String> {
    let mut output = String::new();
    let mut append = |part: &str| -> Result<()> {
        check_output(output.len() + part.len())?;
        output.push_str(part);
        Ok(())
    };
    let mut last = 0;
    let mut count = 0;
    while let Some(hit) = search.next()? {
        count += 1;
        if count > MAX_MATCHES {
            return Err("regex match count exceeds 4096".into());
        }
        append(&text[last..offsets[hit.start]])?;
        for part in pieces {
            match part {
                Piece::Literal(s) => append(s)?,
                Piece::Group(id) => {
                    if let Some((start, end)) = hit.span(*id) {
                        append(&text[offsets[start]..offsets[end]])?;
                    }
                }
            }
        }
        // Empty matches advance the search, never the unconsumed input.
        last = offsets[hit.end];
        if !all {
            break;
        }
    }
    append(&text[last..])?;
    Ok(output)
}
