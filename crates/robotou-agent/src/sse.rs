//! Incremental Server-Sent Events parser over a `BufRead`.
//!
//! Handles `event:` and multi-line `data:` fields, `:` comment lines, CRLF or LF line endings and
//! blank-line dispatch. An event without data is not dispatched. A final event that is not
//! terminated by a blank line is discarded, as the specification says.

use std::io::{self, BufRead};

/// One dispatched event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` name, `"message"` when absent.
    pub event: String,
    /// The `data:` lines joined with `\n`.
    pub data: String,
}

/// Reads events one at a time from a buffered reader.
pub struct SseReader<R: BufRead> {
    reader: R,
    event: Option<String>,
    data: Vec<String>,
    line: Vec<u8>,
}

impl<R: BufRead> SseReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            event: None,
            data: Vec::new(),
            line: Vec::new(),
        }
    }

    /// The next event, or `None` at end of stream.
    pub fn next_event(&mut self) -> io::Result<Option<SseEvent>> {
        loop {
            self.line.clear();
            let n = self.reader.read_until(b'\n', &mut self.line)?;
            if n == 0 {
                return Ok(None);
            }
            if self.line.last() == Some(&b'\n') {
                self.line.pop();
            }
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            if self.line.is_empty() {
                if let Some(ev) = self.dispatch() {
                    return Ok(Some(ev));
                }
                continue;
            }
            if self.line[0] == b':' {
                continue;
            }
            let text = String::from_utf8_lossy(&self.line).into_owned();
            let (field, value) = match text.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (text.as_str(), ""),
            };
            match field {
                "event" => self.event = Some(value.to_string()),
                "data" => self.data.push(value.to_string()),
                _ => {}
            }
        }
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        if self.data.is_empty() {
            return None;
        }
        let data = self.data.join("\n");
        self.data.clear();
        Some(SseEvent {
            event: event.unwrap_or_else(|| "message".to_string()),
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    fn events(input: &str) -> Vec<SseEvent> {
        let mut r = SseReader::new(Cursor::new(input.as_bytes().to_vec()));
        let mut out = Vec::new();
        while let Some(ev) = r.next_event().unwrap() {
            out.push(ev);
        }
        out
    }

    fn ev(event: &str, data: &str) -> SseEvent {
        SseEvent {
            event: event.into(),
            data: data.into(),
        }
    }

    #[test]
    fn event_and_data() {
        let got = events("event: message_start\ndata: {\"a\":1}\n\n");
        assert_eq!(got, vec![ev("message_start", "{\"a\":1}")]);
    }

    #[test]
    fn data_without_event_name_is_message() {
        assert_eq!(events("data: hi\n\n"), vec![ev("message", "hi")]);
    }

    #[test]
    fn multi_line_data_is_joined_with_newlines() {
        let got = events("data: line one\ndata: line two\ndata:\ndata: four\n\n");
        assert_eq!(got, vec![ev("message", "line one\nline two\n\nfour")]);
    }

    #[test]
    fn comments_are_ignored() {
        let got = events(": keep-alive\ndata: x\n: another\n\n");
        assert_eq!(got, vec![ev("message", "x")]);
    }

    #[test]
    fn crlf_line_endings() {
        let got = events("event: ping\r\ndata: {}\r\n\r\nevent: error\r\ndata: e\r\n\r\n");
        assert_eq!(got, vec![ev("ping", "{}"), ev("error", "e")]);
    }

    #[test]
    fn only_one_leading_space_is_stripped() {
        let got = events("data:  two spaces\n\n");
        assert_eq!(got, vec![ev("message", " two spaces")]);
    }

    #[test]
    fn field_without_colon_has_empty_value() {
        assert_eq!(events("data\n\n"), vec![ev("message", "")]);
    }

    #[test]
    fn blank_line_without_data_dispatches_nothing() {
        assert_eq!(
            events("event: ping\n\n\n\ndata: x\n\n"),
            vec![ev("message", "x")]
        );
    }

    #[test]
    fn unterminated_final_event_is_discarded() {
        assert_eq!(
            events("data: a\n\ndata: b\n"),
            vec![ev("message", "a")],
            "an event without the closing blank line is not dispatched"
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        assert_eq!(
            events("id: 7\nretry: 100\ndata: z\n\n"),
            vec![ev("message", "z")]
        );
    }

    #[test]
    fn incremental_reads_one_byte_at_a_time() {
        let input = b"event: a\r\ndata: 1\r\n\r\nevent: b\r\ndata: 2\r\n\r\n".to_vec();
        let reader = BufReader::with_capacity(1, Cursor::new(input));
        let mut r = SseReader::new(reader);
        assert_eq!(r.next_event().unwrap(), Some(ev("a", "1")));
        assert_eq!(r.next_event().unwrap(), Some(ev("b", "2")));
        assert_eq!(r.next_event().unwrap(), None);
    }

    #[test]
    fn invalid_utf8_is_replaced_not_fatal() {
        let mut bytes = b"data: ok ".to_vec();
        bytes.push(0xff);
        bytes.extend_from_slice(b"\n\n");
        let mut r = SseReader::new(Cursor::new(bytes));
        let got = r.next_event().unwrap().unwrap();
        assert!(got.data.starts_with("ok "));
    }
}
