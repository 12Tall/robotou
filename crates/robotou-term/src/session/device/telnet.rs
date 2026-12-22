//! Streaming Telnet NVT codec. A control sequence may span any number of reads.
use super::Size;

const IAC: u8 = 255;
const WILL: u8 = 251;
const WONT: u8 = 252;
const DO: u8 = 253;
const DONT: u8 = 254;
const SB: u8 = 250;
const SE: u8 = 240;
const ECHO: u8 = 1;
const SGA: u8 = 3;
const TTYPE: u8 = 24;
const NAWS: u8 = 31;

#[derive(Default)]
enum State {
    #[default]
    Text,
    Command,
    Option(u8),
    Sub,
    SubCommand,
}

#[derive(Default)]
pub(super) struct Codec {
    state: State,
    sub: Vec<u8>,
    peer: u32,
    local: u32,
    cr: bool,
}

fn escape(output: &mut Vec<u8>, byte: u8) {
    output.push(byte);
    if byte == IAC {
        output.push(IAC);
    }
}

pub(super) fn encode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut input = bytes.iter().copied().peekable();
    while let Some(b) = input.next() {
        match b {
            b'\r' | b'\n' => {
                if b == b'\r' && input.peek() == Some(&b'\n') {
                    input.next();
                }
                out.extend_from_slice(b"\r\n");
            }
            _ => escape(&mut out, b),
        }
    }
    out
}

impl Codec {
    pub(super) fn resize(&self, (rows, cols): Size, out: &mut Vec<u8>) {
        if self.local & (1 << NAWS) == 0 {
            return;
        }
        out.extend([IAC, SB, NAWS]);
        for b in cols.to_be_bytes().into_iter().chain(rows.to_be_bytes()) {
            escape(out, b);
        }
        out.extend([IAC, SE]);
    }
    fn option(&mut self, cmd: u8, key: u8, size: Size, out: &mut Vec<u8>) {
        let (flags, supported, yes, no) = match cmd {
            DO | DONT => (
                &mut self.local,
                matches!(key, SGA | NAWS | TTYPE),
                WILL,
                WONT,
            ),
            _ => (&mut self.peer, matches!(key, ECHO | SGA), DO, DONT),
        };
        let mask = 1u32.checked_shl(key.into()).unwrap_or(0);
        let enabled = *flags & mask != 0;
        if matches!(cmd, DONT | WONT) {
            if enabled {
                *flags &= !mask;
                out.extend([IAC, no, key]);
            }
        } else if !supported {
            out.extend([IAC, no, key]);
        } else if !enabled {
            *flags |= mask;
            out.extend([IAC, yes, key]);
            if key == NAWS {
                self.resize(size, out);
            }
        }
    }
    fn data(&mut self, b: u8, text: &mut Vec<u8>) {
        if !(self.cr && b == 0) {
            text.push(b);
        }
        self.cr = b == b'\r';
    }
    pub(super) fn read(&mut self, bytes: &[u8], size: Size, text: &mut Vec<u8>, out: &mut Vec<u8>) {
        use State::*;
        for &b in bytes {
            self.state = match self.state {
                Text if b == IAC => Command,
                Text => {
                    self.data(b, text);
                    Text
                }
                Command => match b {
                    WILL | WONT | DO | DONT => Option(b),
                    SB => {
                        self.sub.clear();
                        Sub
                    }
                    IAC => {
                        self.data(IAC, text);
                        Text
                    }
                    _ => Text,
                },
                Option(cmd) => {
                    self.option(cmd, b, size, out);
                    Text
                }
                Sub if b == IAC => SubCommand,
                SubCommand if b == SE => {
                    if self.local & (1 << TTYPE) != 0 && self.sub == [TTYPE, 1] {
                        out.extend([IAC, SB, TTYPE, 0]);
                        out.extend_from_slice(b"xterm-256color");
                        out.extend([IAC, SE]);
                    }
                    Text
                }
                Sub | SubCommand => {
                    // Only TTYPE SEND needs a payload. Retain a third byte to reject excess data.
                    if self.sub.len() < 3 {
                        self.sub.push(b);
                    }
                    Sub
                }
            };
        }
    }
}
