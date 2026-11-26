//! JSON-RPC message framing: `Content-Length` headers followed by a JSON body, as the language
//! server protocol defines it. Generic over `BufRead` / `Write` so tests can use in-memory pipes.

use std::io::{self, BufRead, Write};

use serde_json::Value;

/// Largest message body accepted. Language servers send big symbol lists, but nothing near this.
pub const MAX_BODY: usize = 256 * 1024 * 1024;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Reads one framed message.
///
/// Returns `Ok(None)` when the stream ends cleanly before a new message starts. Header names are
/// matched case-insensitively, `Content-Length` is required, and other headers (such as
/// `Content-Type`) are ignored.
pub fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut length: Option<usize> = None;
    let mut saw_header = false;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            if saw_header {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream ended inside a message header",
                ));
            }
            return Ok(None);
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        saw_header = true;
        let Some((name, value)) = line.split_once(':') else {
            return Err(invalid(format!("bad header line: {line:?}")));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed: usize = value
                .trim()
                .parse()
                .map_err(|_| invalid(format!("bad Content-Length: {:?}", value.trim())))?;
            if parsed > MAX_BODY {
                return Err(invalid(format!("message of {parsed} bytes is too large")));
            }
            length = Some(parsed);
        }
    }
    let length = length.ok_or_else(|| invalid("message has no Content-Length header"))?;
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|err| invalid(format!("bad JSON body: {err}")))
}

/// Writes one message with its `Content-Length` header and flushes.
pub fn write_message(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(message).map_err(|err| invalid(err.to_string()))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Cursor, Read};

    use serde_json::json;

    use super::*;

    /// Hands out its bytes one at a time, to exercise partial reads.
    struct Trickle {
        data: Vec<u8>,
        pos: usize,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.data[self.pos];
            self.pos += 1;
            Ok(1)
        }
    }

    fn frame(body: &str) -> Vec<u8> {
        format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
    }

    #[test]
    fn writes_and_reads_back() {
        let mut out = Vec::new();
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        write_message(&mut out, &msg).unwrap();
        let mut reader = BufReader::new(Cursor::new(out));
        assert_eq!(read_message(&mut reader).unwrap(), Some(msg));
        assert_eq!(read_message(&mut reader).unwrap(), None);
    }

    #[test]
    fn partial_reads_still_give_whole_messages() {
        let body = r#"{"jsonrpc":"2.0","method":"x","params":{"text":"héllo 😀"}}"#;
        let data = frame(body);
        let mut reader = BufReader::with_capacity(3, Trickle { data, pos: 0 });
        let value = read_message(&mut reader).unwrap().unwrap();
        assert_eq!(value["params"]["text"], "héllo 😀");
    }

    #[test]
    fn several_messages_back_to_back() {
        let mut data = frame(r#"{"id":1}"#);
        data.extend(frame(r#"{"id":2}"#));
        data.extend(frame(r#"{"id":3}"#));
        let mut reader = BufReader::new(Cursor::new(data));
        for id in 1..=3 {
            let value = read_message(&mut reader).unwrap().unwrap();
            assert_eq!(value["id"], id);
        }
        assert_eq!(read_message(&mut reader).unwrap(), None);
    }

    #[test]
    fn header_names_are_case_insensitive_and_content_type_is_ignored() {
        let body = r#"{"id":7}"#;
        let raw = format!(
            "content-type: application/vscode-jsonrpc; charset=utf-8\r\nCONTENT-LENGTH: {}\r\n\r\n{body}",
            body.len()
        );
        let mut reader = BufReader::new(Cursor::new(raw.into_bytes()));
        assert_eq!(read_message(&mut reader).unwrap().unwrap()["id"], 7);
    }

    #[test]
    fn header_without_colon_is_an_error() {
        let mut reader = BufReader::new(Cursor::new(b"Content-Length 5\r\n\r\nhello".to_vec()));
        let err = read_message(&mut reader).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn missing_or_bad_length_is_an_error() {
        let mut reader = BufReader::new(Cursor::new(b"X-Other: 1\r\n\r\n{}".to_vec()));
        assert_eq!(
            read_message(&mut reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut reader = BufReader::new(Cursor::new(b"Content-Length: many\r\n\r\n{}".to_vec()));
        assert_eq!(
            read_message(&mut reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn bad_json_body_is_an_error() {
        let mut reader = BufReader::new(Cursor::new(frame("{not json")));
        assert_eq!(
            read_message(&mut reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn stream_ending_inside_headers_is_an_error() {
        let mut reader = BufReader::new(Cursor::new(b"Content-Length: 4\r\n".to_vec()));
        assert_eq!(
            read_message(&mut reader).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn truncated_body_is_an_error() {
        let mut reader = BufReader::new(Cursor::new(
            b"Content-Length: 50\r\n\r\n{\"id\":1}".to_vec(),
        ));
        assert_eq!(
            read_message(&mut reader).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}
