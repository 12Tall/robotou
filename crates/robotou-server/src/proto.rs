//! The wire format between robotou and its server: length-prefixed frames of one kind each.
//!
//! A frame is a 4-byte big-endian length (of what follows), a kind byte and a body of at most
//! [`MAX_BODY`] bytes. Control frames carry JSON; [`Kind::Input`] and [`Kind::Output`] carry the
//! terminal's bytes as they are.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol version both ends must speak.
pub const VERSION: u32 = 1;

/// The largest body a frame may carry. A bigger one ends the connection.
pub const MAX_BODY: usize = 1 << 20;

/// What a frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Client → server, first: [`Hello`].
    Hello = 1,
    /// Server → client, answering `Hello`: [`Welcome`].
    Welcome = 2,
    /// Client → server: [`Request`].
    Request = 3,
    /// Server → client: [`Reply`].
    Reply = 4,
    /// Client → server: keys for the attached session.
    Input = 5,
    /// Server → client: what the attached session printed.
    Output = 6,
    /// Server → client: [`Event`].
    Event = 7,
}

impl Kind {
    fn from_byte(byte: u8) -> Option<Kind> {
        Some(match byte {
            1 => Kind::Hello,
            2 => Kind::Welcome,
            3 => Kind::Request,
            4 => Kind::Reply,
            5 => Kind::Input,
            6 => Kind::Output,
            7 => Kind::Event,
            _ => return None,
        })
    }
}

/// One frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub body: Vec<u8>,
}

impl Frame {
    pub fn new(kind: Kind, body: impl Into<Vec<u8>>) -> Frame {
        Frame {
            kind,
            body: body.into(),
        }
    }

    /// A frame of `kind` with `value` as its JSON body.
    pub fn json(kind: Kind, value: &impl Serialize) -> Frame {
        Frame::new(
            kind,
            serde_json::to_vec(value).expect("protocol values serialize"),
        )
    }

    /// The body read as JSON of type `T`.
    pub fn parse<T: for<'de> Deserialize<'de>>(&self) -> io::Result<T> {
        serde_json::from_slice(&self.body).map_err(|e| invalid(format!("bad {:?}: {e}", self.kind)))
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Writes `frame` whole. Bodies over [`MAX_BODY`] are refused.
pub fn write_frame(out: &mut impl Write, frame: &Frame) -> io::Result<()> {
    if frame.body.len() > MAX_BODY {
        return Err(invalid(format!("a frame of {} bytes", frame.body.len())));
    }
    let len = u32::try_from(frame.body.len() + 1).expect("bounded by MAX_BODY");
    let mut bytes = Vec::with_capacity(5 + frame.body.len());
    bytes.extend_from_slice(&len.to_be_bytes());
    bytes.push(frame.kind as u8);
    bytes.extend_from_slice(&frame.body);
    out.write_all(&bytes)?;
    out.flush()
}

/// Reads one frame. `Ok(None)` at a clean end of the stream (between frames).
pub fn read_frame(input: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len - 1 > MAX_BODY {
        return Err(invalid(format!("a frame of {len} bytes")));
    }
    let mut bytes = vec![0u8; len];
    input.read_exact(&mut bytes)?;
    let kind = Kind::from_byte(bytes[0]).ok_or_else(|| invalid(format!("kind {}", bytes[0])))?;
    bytes.remove(0);
    Ok(Some(Frame { kind, body: bytes }))
}

/// The first frame of a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    /// The hex token from the server's token file.
    pub token: String,
}

/// The server's answer to [`Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub version: u32,
    /// The robotou version of the server.
    #[serde(default)]
    pub server: String,
    /// Set when the server refuses the client; the connection then ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a client asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// The sessions running.
    List,
    /// Show the session `name` on this connection, making it (running `shell` in `cwd`) when
    /// it is not there. The reply is followed by an `Output` frame with its current screen.
    Attach {
        name: String,
        cwd: String,
        /// The program to start; empty for the default shell.
        #[serde(default)]
        shell: String,
        rows: u16,
        cols: u16,
    },
    /// The attached session's new size.
    Resize { rows: u16, cols: u16 },
    /// End the session `name`.
    Kill { name: String },
    /// End every session and the server.
    Stop,
}

/// A request: an operation and the id its reply carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub op: Op,
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyError {
    pub code: String,
    pub message: String,
}

/// The answer to the request `id`: `ok` or `error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ReplyError>,
}

impl Reply {
    pub fn ok(id: u64, value: impl Serialize) -> Reply {
        Reply {
            id,
            ok: Some(serde_json::to_value(value).expect("protocol values serialize")),
            error: None,
        }
    }

    pub fn error(id: u64, code: &str, message: impl Into<String>) -> Reply {
        Reply {
            id,
            ok: None,
            error: Some(ReplyError {
                code: code.to_string(),
                message: message.into(),
            }),
        }
    }
}

/// One session, as [`Op::List`] reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub name: String,
    /// Connections showing it now.
    pub clients: u32,
    /// When it last printed something, in seconds since the epoch.
    pub activity: u64,
    /// The program in front, where the system tells (Linux); else the shell.
    pub command: String,
    /// The folder its shell is in, where the system tells (Linux); else where it started.
    pub dir: String,
}

/// Something that happened to the attached session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// Its program ended with this code.
    Exited { code: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_go_through_whole_and_end_cleanly() {
        let mut wire = Vec::new();
        let hello = Frame::json(
            Kind::Hello,
            &Hello {
                version: VERSION,
                token: "ab".into(),
            },
        );
        write_frame(&mut wire, &hello).unwrap();
        write_frame(&mut wire, &Frame::new(Kind::Input, b"ls\r".to_vec())).unwrap();
        let mut input = wire.as_slice();
        let first = read_frame(&mut input).unwrap().unwrap();
        assert_eq!(first.kind, Kind::Hello);
        assert_eq!(first.parse::<Hello>().unwrap().token, "ab");
        assert_eq!(
            read_frame(&mut input).unwrap().unwrap(),
            Frame::new(Kind::Input, b"ls\r".to_vec())
        );
        assert_eq!(read_frame(&mut input).unwrap(), None, "a clean end");
    }

    #[test]
    fn oversized_unknown_and_cut_frames_are_errors() {
        let big = Frame::new(Kind::Output, vec![0; MAX_BODY + 1]);
        assert!(write_frame(&mut Vec::new(), &big).is_err());
        let mut wire = ((MAX_BODY + 2) as u32).to_be_bytes().to_vec();
        wire.push(6);
        assert!(read_frame(&mut wire.as_slice()).is_err(), "too long");
        let wire = [0, 0, 0, 1, 99];
        assert!(read_frame(&mut wire.as_slice()).is_err(), "unknown kind");
        let wire = [0, 0, 0, 5, 6, b'a'];
        assert!(read_frame(&mut wire.as_slice()).is_err(), "cut short");
    }

    #[test]
    fn requests_carry_their_operation_inline() {
        let request = Request {
            id: 7,
            op: Op::Attach {
                name: "robotou-x-1".into(),
                cwd: "/p".into(),
                shell: String::new(),
                rows: 24,
                cols: 80,
            },
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["op"], "attach");
        assert_eq!(json["id"], 7);
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
        let stop: Request = serde_json::from_str(r#"{"id":1,"op":"stop"}"#).unwrap();
        assert_eq!(stop.op, Op::Stop);
    }
}
