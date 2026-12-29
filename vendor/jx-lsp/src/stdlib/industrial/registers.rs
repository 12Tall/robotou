//! Read-only Modbus/TCP function 03. No network or device I/O here.
use super::Result;

pub(super) const MAX_WORDS: usize = 4096;
pub(super) const MAX_FRAME: usize = 259;

#[derive(Debug)]
pub struct Bank {
    pub(super) unit: u8,
    pub(super) first: u16,
    pub(super) words: Vec<u16>,
}

impl Bank {
    pub(super) fn new(unit: u8, first: u16, words: Vec<u16>) -> Result<Self> {
        if !(1..=MAX_WORDS).contains(&words.len()) || first as usize + words.len() > 65536 {
            return Err("expected 1..4096 registers in the 16-bit address space");
        }
        Ok(Self { unit, first, words })
    }

    pub(super) fn read(&self, start: u16, count: u16) -> Result<&[u16]> {
        let range = start
            .checked_sub(self.first)
            .map(usize::from)
            .and_then(|offset| self.words.get(offset..offset + usize::from(count)));
        range
            .filter(|v| !v.is_empty())
            .ok_or("register range outside device")
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut bytes = vec![self.unit];
        bytes.extend(self.first.to_be_bytes());
        for word in &self.words {
            bytes.extend(word.to_be_bytes());
        }
        bytes
    }

    pub(super) fn decode(data: &[u8]) -> Result<Self> {
        if data.len() < 5 || data.len() % 2 != 1 {
            return Err("invalid register payload");
        }
        Self::new(
            data[0],
            word(&data[1..]),
            data[3..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|w| word(w))
                .collect(),
        )
    }

    pub(super) fn exchange(&self, frame: &[u8]) -> Result<Vec<u8>> {
        let req = Request::parse(frame)?;
        if req.unit != self.unit {
            return Err("request unit does not match device");
        }
        let Ok(words) = self.read(req.start, req.count) else {
            // Valid request, unavailable address: protocol exception 02.
            return Ok(header(req.tx, req.unit, 3, 0x83, 2));
        };
        let size = 2 * words.len();
        let mut reply = header(req.tx, req.unit, (size + 3) as u16, 3, size as u8);
        for v in words {
            reply.extend(v.to_be_bytes());
        }
        Ok(reply)
    }
}

fn word(data: &[u8]) -> u16 {
    u16::from_be_bytes([data[0], data[1]])
}

fn header(tx: u16, unit: u8, len: u16, function: u8, code: u8) -> Vec<u8> {
    let [t0, t1] = tx.to_be_bytes();
    let [l0, l1] = len.to_be_bytes();
    vec![t0, t1, 0, 0, l0, l1, unit, function, code]
}

fn envelope(frame: &[u8]) -> Result<()> {
    // MBAP length counts the unit identifier plus the entire PDU.
    if !(9..=MAX_FRAME).contains(&frame.len())
        || word(&frame[2..]) != 0
        || usize::from(word(&frame[4..])) != frame.len() - 6
    {
        return Err("invalid Modbus/TCP header or length");
    }
    Ok(())
}

struct Request {
    tx: u16,
    unit: u8,
    start: u16,
    count: u16,
}

impl Request {
    fn parse(frame: &[u8]) -> Result<Self> {
        envelope(frame)?;
        if frame.len() != 12 || frame[7] != 3 {
            return Err("expected a read holding registers request");
        }
        let req = Self {
            tx: word(frame),
            unit: frame[6],
            start: word(&frame[8..]),
            count: word(&frame[10..]),
        };
        check_range(req.start, req.count)?;
        Ok(req)
    }
}

fn check_range(start: u16, count: u16) -> Result<()> {
    if !(1..=125).contains(&count) || start.checked_add(count - 1).is_none() {
        return Err("expected 1..125 registers in the 16-bit address space");
    }
    Ok(())
}

pub(super) fn request(tx: u16, unit: u8, start: u16, count: u16) -> Result<Vec<u8>> {
    check_range(start, count)?;
    let [hi, lo] = start.to_be_bytes();
    let mut frame = header(tx, unit, 6, 3, hi);
    frame.push(lo);
    frame.extend(count.to_be_bytes());
    Ok(frame)
}

pub(super) fn response(request: &[u8], reply: &[u8]) -> Result<Vec<u16>> {
    let req = Request::parse(request)?;
    envelope(reply)?;
    if word(reply) != req.tx || reply[6] != req.unit {
        return Err("response transaction or unit mismatch");
    }
    if reply[7] == 0x83 && reply.len() == 9 {
        return Err(match reply[8] {
            1 => "Modbus exception 01: illegal function",
            2 => "Modbus exception 02: illegal address",
            3 => "Modbus exception 03: illegal value",
            4 => "Modbus exception 04: device failure",
            _ => "unsupported Modbus exception",
        });
    }
    let expected = 2 * usize::from(req.count);
    if reply[7] != 3 || usize::from(reply[8]) != expected || reply.len() != 9 + expected {
        return Err("unexpected Modbus function or byte count");
    }
    Ok(reply[9..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|w| word(w))
        .collect())
}
