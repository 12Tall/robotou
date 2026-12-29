mod completion;
mod fix;
mod highlight;
mod navigation;
mod predict;
mod workspace;
pub(super) use completion::{complete, module_path, names_at};
pub(super) use fix::{fixes, warnings};
pub(super) use highlight::{LEGEND, highlight, lexed_end, spans};
pub(super) use navigation::{Signature, describe, members, query, signature};
pub(super) use predict::{matching, predict};

use crate::diagnostic::{classify, quote};
use crate::lexer::{Kind, Pos, Token, editor_tokens};
use crate::module::{ModuleError, editor_path, is_source_path};
use std::path::PathBuf;

pub(super) fn local_path(uri: &str) -> Option<PathBuf> {
    let url = url::Url::parse(uri).ok()?;
    if url.scheme() != "file"
        || url.host_str().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    url.to_file_path()
        .ok()
        .filter(|p| !p.as_os_str().as_encoded_bytes().contains(&0))
}

pub(super) fn file_path(uri: &str) -> Option<PathBuf> {
    let path = local_path(uri)?;
    if !is_source_path(&path) {
        return None;
    }
    editor_path(&path).or(Some(path))
}

/// The name, LSP kind and signature, if known, of each member.
pub(super) type Members = Vec<(String, u8, String)>;

// JX counts scalars and treats U+2028/U+2029 as newlines. Editors count
// UTF-16 code units and split only at LF, CR or CRLF. Walk once in token order.
struct Cursor<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    byte: usize,
    pos: Pos,
    line: usize,
    character: usize,
}

/// The byte offset of an LSP position.
pub(super) fn offset(source: &str, line: usize, character: usize) -> Option<usize> {
    let mut cursor = Cursor::new(source);
    cursor.locate(line, character)?;
    Some(cursor.byte)
}

/// The byte offset of a JX position.
pub(super) fn byte(source: &str, pos: Pos) -> usize {
    let mut cursor = Cursor::new(source);
    cursor.advance(pos);
    cursor.byte
}

pub(super) fn position(source: &str, byte: usize) -> Pos {
    let mut cursor = Cursor::new(source);
    while cursor.byte < byte && cursor.step() {}
    cursor.pos
}

pub(super) fn inline(text: Option<String>) -> String {
    let item = text.map(|text| format!(r#"{{"insertText":{}}}"#, quote(&text)));
    format!(r#"{{"items":[{}]}}"#, item.unwrap_or_default())
}

impl<'a> Cursor<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            chars: source.chars().peekable(),
            byte: 0,
            pos: Pos { line: 1, col: 1 },
            line: 0,
            character: 0,
        }
    }

    fn step(&mut self) -> bool {
        let Some(c) = self.chars.next() else {
            return false;
        };
        self.byte += c.len_utf8();
        if c == '\r' {
            self.byte += usize::from(self.chars.next_if_eq(&'\n').is_some());
        }
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            self.pos.line += 1;
            self.pos.col = 1;
        } else {
            self.pos.col += 1;
        }
        if matches!(c, '\n' | '\r') {
            self.line += 1;
            self.character = 0;
        } else {
            self.character += c.len_utf16();
        }
        true
    }

    fn advance(&mut self, target: Pos) {
        while self.pos < target && self.step() {}
    }

    fn locate(&mut self, line: usize, character: usize) -> Option<Pos> {
        while (self.line, self.character) < (line, character) && self.step() {}
        ((self.line, self.character) == (line, character)).then_some(self.pos)
    }

    fn position(&self, extra: usize) -> String {
        format!(
            r#"{{"line":{},"character":{}}}"#,
            self.line,
            self.character + extra
        )
    }

    fn range(&mut self, pos: Pos, width: usize) -> String {
        self.advance(pos);
        let start = self.position(0);
        let end = self.position(width);
        format!(r#"{{"start":{start},"end":{end}}}"#)
    }
}

pub(super) fn diagnostic(uri: &str, source: &str, err: ModuleError) -> String {
    let mut cursor = Cursor::new(source);
    let (range, message) = if err.source == uri {
        cursor.advance(err.error.pos);
        let width = match cursor.chars.peek() {
            Some('\r' | '\n') | None => 0,
            Some(c) => c.len_utf16(),
        };
        (
            cursor.range(err.error.pos, width),
            quote(&err.error.message),
        )
    } else {
        // Never apply coordinates from an imported module to this document.
        (cursor.range(cursor.pos, 0), quote(&err.to_string()))
    };
    report(&range, 1, &err.error.message, &message)
}

/// `message` is quoted, and can name another file besides `error`.
fn report(range: &str, severity: u8, error: &str, message: &str) -> String {
    let (code, _) = classify(error);
    format!(
        r#"{{"range":{range},"severity":{severity},"source":"jx","code":"{code}","message":{message}}}"#
    )
}

pub(super) fn formatting(source: &str) -> String {
    let Some(new) = crate::formatter::format_document(source) else {
        return "[]".into();
    };
    let mut cursor = Cursor::new(source);
    let start = cursor.position(0);
    cursor.advance(Pos {
        line: usize::MAX,
        col: 1,
    });
    let end = cursor.position(0);
    let text = quote(&new);
    format!(r#"[{{"range":{{"start":{start},"end":{end}}},"newText":{text}}}]"#)
}

const KEYWORDS: &str = "let const fn return try catch throw defer errdefer if else while do for switch case default break continue import from as export class struct interface true false null print";
const TYPES: &str = "bool string i32 int32 i64 int64 u64 f64 float64";

/// Keywords and types, except those that stand for a value or function.
pub(super) fn reserved(name: &str) -> bool {
    !matches!(name, "print" | "true" | "false" | "null")
        && KEYWORDS
            .split(' ')
            .chain(TYPES.split(' '))
            .any(|word| word == name)
}

fn spelling(token: &Token) -> &str {
    match &token.kind {
        Kind::Word(s) => s,
        Kind::Symbol(s) => s,
        _ => "",
    }
}

fn end(token: &Token) -> Pos {
    Pos {
        line: token.end_line,
        col: token.end_col,
    }
}

// LSP SymbolKind and CompletionItemKind have different numeric assignments.
fn declaration(keyword: &str) -> Option<(u8, u8)> {
    Some(match keyword {
        "fn" | "function" => (12, 3),
        "class" => (5, 7),
        "interface" => (11, 8),
        "struct" => (23, 22),
        "const" => (14, 21),
        "let" => (13, 6),
        _ => return None,
    })
}

fn is_comment(token: &Token) -> bool {
    matches!(token.kind, Kind::Symbol("//" | "/*"))
}

pub(super) fn symbols(uri: &str, source: &str) -> String {
    let mut tokens = editor_tokens(source);
    tokens.retain(|token| !is_comment(token));
    let mut cursor = Cursor::new(source);
    let mut depth = 0usize;
    let uri = quote(uri);
    let mut items = Vec::new();
    for pair in tokens.windows(2) {
        match spelling(&pair[0]) {
            "{" => depth += 1,
            "}" => depth = depth.saturating_sub(1),
            keyword if depth == 0 => {
                let Kind::Word(name) = &pair[1].kind else {
                    continue;
                };
                let Some((symbol, _)) = declaration(keyword) else {
                    continue;
                };
                let range = cursor.range(pair[1].pos, name.encode_utf16().count());
                items.push(format!(
                    r#"{{"name":{},"kind":{symbol},"location":{{"uri":{uri},"range":{range}}}}}"#,
                    quote(name)
                ));
            }
            _ => {}
        }
    }
    format!("[{}]", items.join(","))
}
