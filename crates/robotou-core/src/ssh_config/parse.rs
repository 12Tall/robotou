use std::ops::Range;
use std::time::Duration;

pub const MAX_EDITABLE_LINE_BYTES: usize = 16 * 1024;
pub const MAX_EDITABLE_DIRECTIVES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    CrLf,
    None,
}

impl LineEnding {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Self::Lf => b"\n",
            Self::CrLf => b"\r\n",
            Self::None => b"",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct RawLine {
    pub content: Range<usize>,
    pub terminator: Range<usize>,
    pub ending: LineEnding,
    pub line_number: usize,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Directive {
    pub line: usize,
    pub full: Range<usize>,
    pub indent: Range<usize>,
    pub keyword: Range<usize>,
    pub separator: Range<usize>,
    /// The exact raw extent occupied by arguments. Escaped whitespace is inside this range;
    /// separators before an inline comment are outside it.
    pub argument: Range<usize>,
    pub comment: Option<Range<usize>>,
    pub decoded_arguments: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Global,
    Host,
    Match,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Block {
    pub kind: BlockKind,
    pub header: Option<usize>,
    pub start: usize,
    pub owned_end: usize,
    pub end: usize,
    pub first_line: usize,
    pub directives: Vec<usize>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct RawDocument {
    bytes: Vec<u8>,
    pub bom_len: usize,
    pub lines: Vec<RawLine>,
    pub directives: Vec<Directive>,
    pub blocks: Vec<Block>,
    pub reliable: bool,
}

impl std::fmt::Debug for RawLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawLine")
            .field("content_len", &(self.content.end - self.content.start))
            .field(
                "terminator_len",
                &(self.terminator.end - self.terminator.start),
            )
            .field("ending", &self.ending)
            .field("line_number", &self.line_number)
            .finish()
    }
}

impl std::fmt::Debug for Directive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Directive")
            .field("line", &self.line)
            .field("full_len", &(self.full.end - self.full.start))
            .field("indent_len", &(self.indent.end - self.indent.start))
            .field("keyword_len", &(self.keyword.end - self.keyword.start))
            .field(
                "separator_len",
                &(self.separator.end - self.separator.start),
            )
            .field("argument_len", &(self.argument.end - self.argument.start))
            .field("has_comment", &self.comment.is_some())
            .field(
                "decoded_argument_count",
                &self.decoded_arguments.as_ref().map(Vec::len),
            )
            .finish()
    }
}

impl std::fmt::Debug for Block {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Block")
            .field("kind", &self.kind)
            .field("has_header", &self.header.is_some())
            .field("byte_len", &(self.end - self.start))
            .field("owned_len", &(self.owned_end - self.start))
            .field("first_line", &self.first_line)
            .field("directive_count", &self.directives.len())
            .finish()
    }
}

impl std::fmt::Debug for RawDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawDocument")
            .field("bytes_len", &self.bytes.len())
            .field("bom_len", &self.bom_len)
            .field("line_count", &self.lines.len())
            .field("directive_count", &self.directives.len())
            .field("block_count", &self.blocks.len())
            .field("reliable", &self.reliable)
            .finish()
    }
}

impl RawDocument {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn emit(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    pub fn keyword(&self, directive: &Directive) -> &[u8] {
        &self.bytes[directive.keyword.clone()]
    }

    pub fn argument_bytes(&self, directive: &Directive) -> &[u8] {
        &self.bytes[directive.argument.clone()]
    }

    pub fn first_ending(&self) -> LineEnding {
        self.lines
            .iter()
            .find_map(|line| (line.ending != LineEnding::None).then_some(line.ending))
            .unwrap_or(LineEnding::Lf)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseStop {
    Deadline,
    EntryLimit,
    DirectiveLimit,
    LineLimit,
}

pub fn parse_document(bytes: &[u8]) -> RawDocument {
    parse_document_inner(bytes, None, None, &|| Duration::ZERO).0
}

pub(crate) fn parse_document_for_inventory(
    bytes: &[u8],
    max_entries: usize,
    deadline: Duration,
    clock: &dyn Fn() -> Duration,
) -> (RawDocument, Option<ParseStop>) {
    parse_document_inner(bytes, Some(max_entries), Some(deadline), clock)
}

#[cfg(test)]
pub(crate) fn parse_document_with_steps(bytes: &[u8]) -> (RawDocument, usize) {
    let (doc, _, steps) = parse_document_counted(bytes, None, None, &|| Duration::ZERO);
    (doc, steps)
}

fn parse_document_inner(
    bytes: &[u8],
    max_entries: Option<usize>,
    deadline: Option<Duration>,
    clock: &dyn Fn() -> Duration,
) -> (RawDocument, Option<ParseStop>) {
    let (doc, stop, _) = parse_document_counted(bytes, max_entries, deadline, clock);
    (doc, stop)
}

fn parse_document_counted(
    bytes: &[u8],
    max_entries: Option<usize>,
    deadline: Option<Duration>,
    clock: &dyn Fn() -> Duration,
) -> (RawDocument, Option<ParseStop>, usize) {
    let bom_len = usize::from(bytes.starts_with(&[0xef, 0xbb, 0xbf])) * 3;
    let mut lines = Vec::new();
    let mut directives = Vec::new();
    let mut blocks = Vec::new();
    let mut current = Block {
        kind: BlockKind::Global,
        header: None,
        start: bom_len,
        owned_end: bom_len,
        end: bom_len,
        first_line: 1,
        directives: Vec::new(),
    };
    let mut reliable = !bytes.starts_with(&[0xff, 0xfe]) && !bytes.starts_with(&[0xfe, 0xff]);
    let mut stop = None;
    let mut at = bom_len;
    let mut number = 1;
    let mut steps = 0;

    'lines: while at < bytes.len() {
        if deadline.is_some_and(|limit| clock() >= limit) {
            stop = Some(ParseStop::Deadline);
            reliable = false;
            break;
        }
        let start = at;
        while at < bytes.len() && bytes[at] != b'\n' {
            steps += 1;
            at += 1;
            if max_entries.is_some() {
                let scanned = at - start;
                let possible_crlf =
                    scanned == MAX_EDITABLE_LINE_BYTES + 1 && bytes[at - 1] == b'\r';
                if scanned > MAX_EDITABLE_LINE_BYTES && !possible_crlf {
                    stop = Some(ParseStop::LineLimit);
                    reliable = false;
                    break 'lines;
                }
            }
            if deadline.is_some_and(|limit| clock() >= limit) {
                stop = Some(ParseStop::Deadline);
                reliable = false;
                break 'lines;
            }
        }
        if max_entries.is_some() && at == bytes.len() && at - start > MAX_EDITABLE_LINE_BYTES {
            stop = Some(ParseStop::LineLimit);
            reliable = false;
            break;
        }
        let (content_end, term_end, ending) = if at < bytes.len() {
            steps += 1;
            let content_end = if at > start && bytes[at - 1] == b'\r' {
                at - 1
            } else {
                at
            };
            (
                content_end,
                at + 1,
                if content_end < at {
                    LineEnding::CrLf
                } else {
                    LineEnding::Lf
                },
            )
        } else {
            (at, at, LineEnding::None)
        };
        let line = RawLine {
            content: start..content_end,
            terminator: content_end..term_end,
            ending,
            line_number: number,
        };
        let parsed = parse_line(bytes, &line, lines.len(), &mut steps);
        lines.push(line);
        if let ParsedLine::Directive(directive) = parsed {
            let di = directives.len();
            let boundary = bytes[directive.keyword.clone()].eq_ignore_ascii_case(b"host")
                || bytes[directive.keyword.clone()].eq_ignore_ascii_case(b"match");
            if boundary {
                if current.header.is_some() || !current.directives.is_empty() {
                    if max_entries.is_some_and(|limit| blocks.len() >= limit) {
                        stop = Some(ParseStop::EntryLimit);
                        reliable = false;
                        break;
                    }
                    current.end = directive.full.start;
                    blocks.push(current.clone());
                    steps += 1;
                }
                if max_entries.is_some_and(|limit| blocks.len() >= limit) {
                    stop = Some(ParseStop::EntryLimit);
                    reliable = false;
                    break;
                }
                current = Block {
                    kind: if bytes[directive.keyword.clone()].eq_ignore_ascii_case(b"host") {
                        BlockKind::Host
                    } else {
                        BlockKind::Match
                    },
                    header: Some(di),
                    start: directive.full.start,
                    owned_end: directive.full.end,
                    end: bytes.len(),
                    first_line: number,
                    directives: vec![di],
                };
            } else {
                if current.header.is_none()
                    && current.directives.is_empty()
                    && max_entries.is_some_and(|limit| blocks.len() >= limit)
                {
                    stop = Some(ParseStop::EntryLimit);
                    reliable = false;
                    break;
                }
                current.owned_end = directive.full.end;
                current.directives.push(di);
            }
            directives.push(directive);
            if max_entries.is_some() && current.directives.len() > MAX_EDITABLE_DIRECTIVES {
                stop = Some(ParseStop::DirectiveLimit);
                reliable = false;
                break;
            }
        } else if matches!(parsed, ParsedLine::Opaque) {
            reliable = false;
        }
        at = term_end;
        number += 1;
    }

    if bytes.len() == bom_len {
        lines.clear();
    }
    if stop.is_none() && (current.header.is_some() || !current.directives.is_empty()) {
        if max_entries.is_some_and(|limit| blocks.len() >= limit) {
            stop = Some(ParseStop::EntryLimit);
            reliable = false;
        } else {
            current.end = bytes.len();
            blocks.push(current);
            steps += 1;
        }
    }

    (
        RawDocument {
            bytes: bytes.to_vec(),
            bom_len,
            lines,
            directives,
            blocks,
            reliable,
        },
        stop,
        steps,
    )
}

enum ParsedLine {
    Directive(Directive),
    Trivia,
    Opaque,
}

fn parse_line(bytes: &[u8], line: &RawLine, line_index: usize, steps: &mut usize) -> ParsedLine {
    let text = &bytes[line.content.clone()];
    if text.len() > MAX_EDITABLE_LINE_BYTES || std::str::from_utf8(text).is_err() {
        return ParsedLine::Opaque;
    }
    let mut pos = 0;
    while pos < text.len() && matches!(text[pos], b' ' | b'\t') {
        *steps += 1;
        pos += 1;
    }
    let key_start = pos;
    while pos < text.len() && !matches!(text[pos], b' ' | b'\t' | b'=') {
        *steps += 1;
        pos += 1;
    }
    if key_start == pos || text[key_start] == b'#' {
        return ParsedLine::Trivia;
    }
    let key_end = pos;
    if !text[key_start].is_ascii_alphabetic()
        || !text[key_start..key_end]
            .iter()
            .all(u8::is_ascii_alphanumeric)
    {
        return ParsedLine::Opaque;
    }
    let sep_start = pos;
    while pos < text.len() && matches!(text[pos], b' ' | b'\t') {
        *steps += 1;
        pos += 1;
    }
    if pos < text.len() && text[pos] == b'=' {
        *steps += 1;
        pos += 1;
        while pos < text.len() && matches!(text[pos], b' ' | b'\t') {
            *steps += 1;
            pos += 1;
        }
    } else if pos == sep_start {
        return ParsedLine::Opaque;
    }
    let arg_start = pos;
    let Some(lexed) = lex_argument_bytes_counted(&text[arg_start..], steps) else {
        return ParsedLine::Opaque;
    };
    let comment = lexed.comment.map(|offset| arg_start + offset);
    let arg_end = arg_start + lexed.extent_end;
    let absolute = |r: Range<usize>| line.content.start + r.start..line.content.start + r.end;
    ParsedLine::Directive(Directive {
        line: line_index,
        full: line.content.start..line.terminator.end,
        indent: absolute(0..key_start),
        keyword: absolute(key_start..key_end),
        separator: absolute(sep_start..arg_start),
        argument: absolute(arg_start..arg_end),
        comment: comment.map(|offset| absolute(offset..text.len())),
        decoded_arguments: Some(lexed.arguments),
    })
}

struct LexedArguments {
    arguments: Vec<String>,
    comment: Option<usize>,
    extent_end: usize,
}

fn lex_argument_bytes_counted(bytes: &[u8], steps: &mut usize) -> Option<LexedArguments> {
    std::str::from_utf8(bytes).ok()?;
    let mut arguments = Vec::new();
    let mut pos = 0;
    let mut extent_end = 0;
    while pos < bytes.len() {
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            *steps += 1;
            pos += 1;
        }
        if pos == bytes.len() {
            break;
        }
        if bytes[pos] == b'#' {
            *steps += 1;
            return Some(LexedArguments {
                arguments,
                comment: Some(pos),
                extent_end,
            });
        }
        let mut value = Vec::new();
        let mut quote = None;
        while pos < bytes.len() {
            *steps += 1;
            let byte = bytes[pos];
            match quote {
                Some(q) if byte == q => {
                    quote = None;
                    pos += 1;
                }
                Some(_)
                    if byte == b'\\'
                        && pos + 1 < bytes.len()
                        && matches!(bytes[pos + 1], b'\'' | b'"' | b'\\') =>
                {
                    *steps += 1;
                    value.push(bytes[pos + 1]);
                    pos += 2;
                }
                Some(_) if byte == b'\\' => {
                    value.push(byte);
                    pos += 1;
                }
                Some(_) => {
                    value.push(byte);
                    pos += 1;
                }
                None if matches!(byte, b'\'' | b'"') => {
                    quote = Some(byte);
                    pos += 1;
                }
                None if byte == b'\\' && pos + 1 < bytes.len() => {
                    let next = bytes[pos + 1];
                    if matches!(next, b'\'' | b'"' | b'\\') || next == b' ' {
                        *steps += 1;
                        value.push(next);
                        pos += 2;
                    } else {
                        value.push(byte);
                        pos += 1;
                    }
                }
                None if matches!(byte, b' ' | b'\t') => break,
                None => {
                    value.push(byte);
                    pos += 1;
                }
            }
        }
        if quote.is_some() {
            return None;
        }
        extent_end = pos;
        arguments.push(String::from_utf8(value).ok()?);
    }
    Some(LexedArguments {
        arguments,
        comment: None,
        extent_end,
    })
}

fn lex_argument_bytes(bytes: &[u8]) -> Option<LexedArguments> {
    let mut steps = 0;
    lex_argument_bytes_counted(bytes, &mut steps)
}

pub fn lex_arguments(bytes: &[u8]) -> Option<Vec<String>> {
    Some(lex_argument_bytes(bytes)?.arguments)
}

pub fn quote_ssh_token(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'\'' | b'"' | b'\\'))
    {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    debug_assert_eq!(lex_arguments(out.as_bytes()), Some(vec![value.to_string()]));
    out
}
