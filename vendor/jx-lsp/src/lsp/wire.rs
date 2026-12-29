//! LSP base protocol. Limit both headers and body before allocating storage.
use crate::diagnostic::quote;
use crate::lexer::Pos;
use crate::value::{Value, json};
use std::io::{self, BufRead, Read, Write};
use std::rc::Rc;

const START: Pos = Pos { line: 1, col: 1 };

pub(super) fn field(value: &Value, name: &str) -> Value {
    value.property(name, START).unwrap_or(Value::Null)
}

pub(super) fn text(value: &Value, name: &str) -> Option<Rc<str>> {
    match field(value, name) {
        Value::Text(s) => Some(s),
        _ => None,
    }
}

pub(super) fn replacement(params: &Value) -> Option<Rc<str>> {
    let changes = field(params, "contentChanges");
    let Value::Int(n) = field(&changes, "length") else {
        return None;
    };
    if n <= 0 || !matches!(changes, Value::Array(_)) {
        return None;
    }
    // A full replacement supersedes every earlier change in this notification.
    let last = changes.index(&Value::Int(n - 1), START).ok()?;
    if !matches!(field(&last, "range"), Value::Null) {
        return None;
    }
    text(&last, "text")
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid or oversized LSP frame")
}

pub(super) fn read(input: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    if input.fill_buf()?.is_empty() {
        return Ok(None);
    }
    let mut headers = input.by_ref().take(8192);
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        headers.read_line(&mut line)?;
        if !line.ends_with('\n') {
            return Err(invalid());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        let (key, value) = line.split_once(':').ok_or_else(invalid)?;
        if key.eq_ignore_ascii_case("Content-Length") {
            let n = value.trim().parse::<usize>().map_err(|_| invalid())?;
            if n > json::MAX_BYTES || length.replace(n).is_some() {
                return Err(invalid());
            }
        }
    }
    let mut body = vec![0; length.ok_or_else(invalid)?];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

pub(super) struct Message {
    pub id: Option<String>,
    pub method: Rc<str>,
    pub params: Value,
}

impl Message {
    pub fn parse(bytes: &[u8]) -> Result<Self, i32> {
        let body = std::str::from_utf8(bytes).map_err(|_| -32700)?;
        let json = json::parse(body, START, &Default::default()).map_err(|_| -32700)?;
        if text(&json, "jsonrpc").as_deref() != Some("2.0") {
            return Err(-32600);
        }
        let id = match field(&json, "id") {
            Value::Int(n) => Some(n.to_string()),
            Value::Long(n) => Some(n.to_string()),
            Value::Text(s) => Some(quote(&s)),
            Value::Null => None,
            _ => return Err(-32600),
        };
        Ok(Self {
            id,
            method: text(&json, "method").ok_or(-32600)?,
            params: field(&json, "params"),
        })
    }
}

pub(super) fn send(output: &mut impl Write, body: &str) -> io::Result<()> {
    write!(output, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    output.flush()
}

pub(super) fn error(output: &mut impl Write, id: &str, code: i32) -> io::Result<()> {
    let message = match code {
        -32700 => "Parse error",
        -32601 => "Method not found",
        -32602 => "Invalid params",
        -32803 => "Rename conflicts with another name or would produce invalid JX",
        -32002 => "Server not initialized",
        _ => "Invalid request",
    };
    send(
        output,
        &format!(
            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":"{message}"}}}}"#
        ),
    )
}
