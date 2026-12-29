extern crate alloc;
use self::alloc::{borrow::ToOwned, string::String};

#[derive(Debug, PartialEq)]
pub(crate) struct Event {
    pub kind: &'static str,
    pub key: String,
    pub x: i32,
    pub y: i32,
    pub button: i32,
}

impl Event {
    pub fn new(kind: &'static str, key: &str) -> Self {
        Self {
            kind,
            key: key.to_owned(),
            x: 0,
            y: 0,
            button: -1,
        }
    }
}

fn mouse(data: &[u8], press: bool) -> Option<Event> {
    let mut fields = core::str::from_utf8(data).ok()?.split(';');
    let mut next = || {
        let s = fields.next()?;
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse::<u16>().ok().map(i32::from)
    };
    let (b, x, y) = (next()?, next()?, next()?);
    if x == 0 || y == 0 || b > 127 || fields.next().is_some() {
        return None;
    }
    let key = match (b & !28, press) {
        (0..=2, true) => "down",
        (0..=2, false) => "up",
        (32..=34, true) => "drag",
        (35, true) => "move",
        (64, true) => "wheelUp",
        (65, true) => "wheelDown",
        _ => return None,
    };
    Some(Event {
        kind: "mouse",
        key: key.into(),
        x,
        y,
        button: b & 3,
    })
}

fn escape(s: &[u8], allow_mouse: bool) -> Option<Event> {
    let key = match s {
        b"[A" | b"OA" => "up",
        b"[B" | b"OB" => "down",
        b"[C" | b"OC" => "right",
        b"[D" | b"OD" => "left",
        b"[H" | b"OH" | b"[1~" => "home",
        b"[F" | b"OF" | b"[4~" => "end",
        b"[3~" => "delete",
        b"[5~" => "pageUp",
        b"[6~" => "pageDown",
        b"[Z" => "backTab",
        [b'[', b'<', data @ .., suffix @ (b'M' | b'm')] if allow_mouse => {
            return mouse(data, *suffix == b'M');
        }
        _ => return None,
    };
    Some(Event::new("key", key))
}

// None means retain the partial sequence for the next serial read.
pub(super) fn decode(s: &[u8], expired: bool, allow_mouse: bool) -> Option<(Event, usize)> {
    let unknown = |n| Some((Event::new("unknown", ""), n));
    let key = |name: &str| Some((Event::new("key", name), 1));
    let first = *s.first()?;
    match first {
        3 => key("ctrlC"),
        4 => key("ctrlD"),
        8 | 127 => key("backspace"),
        9 => key("tab"),
        10 | 13 => key("enter"),
        27 => {
            if s.len() == 1 && !expired {
                return None;
            }
            if !matches!(s.get(1), Some(b'[' | b'O')) {
                return key("escape");
            }
            let end = s
                .iter()
                .take(64)
                .enumerate()
                .skip(2)
                .find(|(_, c)| (0x40..=0x7e).contains(*c));
            if let Some((i, _)) = end {
                return Some((
                    escape(&s[1..=i], allow_mouse).unwrap_or_else(|| Event::new("unknown", "")),
                    i + 1,
                ));
            }
            if expired || s.len() >= 64 {
                unknown(s.len().min(64))
            } else {
                None
            }
        }
        0..=31 => unknown(1),
        _ => {
            let n = match first {
                32..=126 => 1,
                194..=223 => 2,
                224..=239 => 3,
                240..=244 => 4,
                _ => return unknown(1),
            };
            match core::str::from_utf8(&s[..n.min(s.len())]) {
                Ok(t) if !t.chars().any(char::is_control) => Some((Event::new("key", t), n)),
                Err(e) if e.error_len().is_none() && !expired => None,
                _ => unknown(1),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoder_retains_fragments_and_limits_bad_input() {
        for frame in ["\x1b[A", "\x1b[<0;7;14M", "\x1b[<0;7;14m", "💡"] {
            let bytes = frame.as_bytes();
            for i in 0..bytes.len() {
                assert_eq!(decode(&bytes[..i], false, true), None)
            }
            let (e, n) = decode(bytes, false, true).unwrap();
            assert_ne!(e.kind, "unknown");
            assert_eq!(n, bytes.len());
        }
        for bad in [
            b"\x1b[<0;0;2M".as_slice(),
            b"\x1b[<1;2;3;4M",
            b"\x1b[<0;1;65536M",
            b"\xff",
            b"\x1b[",
        ] {
            assert_eq!(decode(bad, true, true).unwrap().0.kind, "unknown");
        }
        assert_eq!(
            decode(b"\x1b[<0;1;2M", false, false).unwrap().0.kind,
            "unknown"
        );
        let long = format!("\x1b[{}", "9".repeat(90));
        assert_eq!(decode(long.as_bytes(), false, true).unwrap().1, 64);
    }
}
