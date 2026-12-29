use super::*;
use std::fmt::Write;

// Indices in the semanticTokensProvider legend, in protocol order.
pub(crate) const LEGEND: &str =
    r#"["keyword","type","function","variable","property","string","number","comment","operator"]"#;

#[derive(Clone, Copy)]
enum Color {
    Keyword,
    Type,
    Function,
    Variable,
    Property,
    String,
    Number,
    Comment,
    Operator,
}

fn color(token: &Token, prev: &str, next: &str, adjacent: bool) -> Option<Color> {
    use Color::*;
    Some(match &token.kind {
        Kind::End => return None,
        Kind::Number(_) | Kind::RadixInt(_) => Number,
        Kind::Template { .. } | Kind::Text(_) => String,
        Kind::Symbol("//" | "/*") => Comment,
        Kind::Symbol("(" | ")" | "{" | "}" | "[" | "]" | "," | ";" | ".") => return None,
        Kind::Symbol(_) => Operator,
        Kind::Word(_) if matches!(prev, "." | "?.") && next != "(" => Property,
        Kind::Word(_) if matches!(prev, "class" | "struct" | "interface") => Type,
        Kind::Word(name)
            if matches!(
                name.as_str(),
                "try" | "catch" | "throw" | "defer" | "errdefer"
            ) =>
        {
            if matches!(prev, "fn" | "function" | "." | "?.")
                || next == "(" && (name != "catch" || prev != "}") && (name != "throw" || adjacent)
            {
                Function
            } else if matches!(prev, "const" | "let")
                || name == "try" && next != "{"
                || name == "catch" && prev != "}"
            {
                Variable
            } else {
                Keyword
            }
        }
        Kind::Word(name)
            if KEYWORDS.split_whitespace().any(|w| w == name) || name == "function" =>
        {
            Keyword
        }
        Kind::Word(name) if TYPES.split_whitespace().any(|w| w == name) || name == "JSON" => Type,
        Kind::Word(_) if next == "(" || matches!(prev, "fn" | "function") => Function,
        Kind::Word(_) => Variable,
    })
}

#[derive(Default)]
struct Encoder {
    data: String,
    line: usize,
    column: usize,
}

impl Encoder {
    fn push(&mut self, line: usize, column: usize, length: usize, color: Color) {
        if length == 0 {
            return;
        }
        let dy = line - self.line;
        let dx = if dy == 0 {
            column - self.column
        } else {
            column
        };
        if !self.data.is_empty() {
            self.data.push(',');
        }
        write!(self.data, "{dy},{dx},{length},{},0", color as u8).unwrap();
        self.line = line;
        self.column = column;
    }
}

/// Colour spans in byte offsets for a terminal, using the jx-lsp colours:
/// 0 keyword, 1 type, 2 function, 3 variable, 4 property, 5 string,
/// 6 number, 7 comment, 8 operator.
pub(crate) fn spans(source: &str) -> Vec<(usize, usize, u8)> {
    let tokens = editor_tokens(source);
    let mut cursor = Cursor::new(source);
    let mut out = vec![];
    let mut prev = "";
    for (i, token) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1).map_or("", spelling);
        let adjacent = tokens.get(i + 1).is_some_and(|t| end(token) == t.pos);
        let color = color(token, prev, next, adjacent);
        if !is_comment(token) {
            prev = spelling(token);
        }
        let Some(color) = color else { continue };
        cursor.advance(token.pos);
        let start = cursor.byte;
        cursor.advance(end(token));
        out.push((start, cursor.byte, color as u8));
    }
    out
}

/// Byte offset where the editor lexer stopped. Text after it that opens a
/// string, template or comment was left unterminated.
pub(crate) fn lexed_end(source: &str) -> usize {
    let tokens = editor_tokens(source);
    let mut cursor = Cursor::new(source);
    if let Some(last) = tokens.iter().rev().find(|t| !matches!(t.kind, Kind::End)) {
        cursor.advance(end(last));
    }
    cursor.byte
}

pub(crate) fn highlight(source: &str) -> String {
    let tokens = editor_tokens(source);
    let mut cursor = Cursor::new(source);
    let mut out = Encoder::default();
    let mut prev = "";
    for (i, token) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1).map_or("", spelling);
        let adjacent = tokens.get(i + 1).is_some_and(|t| end(token) == t.pos);
        let color = color(token, prev, next, adjacent);
        if !is_comment(token) {
            prev = spelling(token);
        }
        let Some(color) = color else { continue };
        cursor.advance(token.pos);
        // Split multiline comments and template fragments even for clients
        // that cannot display a token spanning multiple lines.
        let mut column = cursor.character;
        while cursor.pos < end(token) {
            if matches!(cursor.chars.peek(), Some('\r' | '\n')) {
                out.push(cursor.line, column, cursor.character - column, color);
                column = 0;
            }
            if !cursor.step() {
                break;
            }
        }
        out.push(cursor.line, column, cursor.character - column, color);
    }
    format!(r#"{{"data":[{}]}}"#, out.data)
}
