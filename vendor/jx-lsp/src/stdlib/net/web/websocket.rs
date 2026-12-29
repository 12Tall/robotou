//! RFC 6455 client handshake and text messages. The accept value is a
//! protocol check only. It does not authenticate the remote endpoint.
use super::*;

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for block in data.chunks(3) {
        let mut group = [0; 4];
        group[1..=block.len()].copy_from_slice(block);
        let bits = u32::from_be_bytes(group);
        for i in 0..4 {
            out.push(if i > block.len() {
                '='
            } else {
                TABLE[((bits >> (18 - 6 * i)) & 63) as usize] as char
            });
        }
    }
    out
}
fn random() -> io::Result<[u8; 4]> {
    crate::stdlib::system::secure_i32()
        .map(i32::to_ne_bytes)
        .map_err(Error::other)
}
pub(super) fn key() -> io::Result<String> {
    let mut bytes = [0; 16];
    for part in bytes.as_chunks_mut::<4>().0 {
        part.copy_from_slice(&random()?);
    }
    Ok(base64(&bytes))
}

// SHA-1 of the fixed 24-byte base64 challenge and the 36-byte protocol GUID.
fn accept(key: &str) -> String {
    let mut blocks = [0u8; 128];
    blocks[..24].copy_from_slice(key.as_bytes());
    blocks[24..60].copy_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    blocks[60] = 0x80;
    blocks[120..].copy_from_slice(&480u64.to_be_bytes());
    let mut state = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    for block in blocks.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (dst, chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *dst = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in w.into_iter().enumerate() {
            let (f, k) = match i {
                0..20 => ((b & c) | (!b & d), 0x5a827999),
                20..40 => (b ^ c ^ d, 0x6ed9eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            [a, b, c, d, e] = [next, a, b.rotate_left(30), c, d];
        }
        for (v, n) in state.iter_mut().zip([a, b, c, d, e]) {
            *v = v.wrapping_add(n);
        }
    }
    base64(
        &state
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect::<Vec<_>>(),
    )
}

pub(super) fn verify(status: i32, fields: &Headers, key: &str) -> io::Result<()> {
    let token = |name: &str, value: &str| {
        fields
            .iter()
            .any(|(k, v)| k == name && v.split(',').any(|w| w.trim().eq_ignore_ascii_case(value)))
    };
    if status != 101
        || !token("connection", "upgrade")
        || !token("upgrade", "websocket")
        || single(fields, "sec-websocket-accept")? != Some(accept(key).as_str())
        || single(fields, "sec-websocket-extensions")?.is_some()
        || single(fields, "sec-websocket-protocol")?.is_some()
    {
        return Err(Error::other("invalid WebSocket upgrade"));
    }
    Ok(())
}

fn send(w: &mut Wire, opcode: u8, data: &[u8]) -> io::Result<()> {
    if data.len() > BODY {
        return Err(Error::other("WebSocket message too large"));
    }
    let mut frame = Vec::with_capacity(data.len() + 14);
    frame.push(0x80 | opcode);
    match data.len() {
        0..=125 => frame.push(0x80 | data.len() as u8),
        126..=65535 => {
            frame.push(0xfe);
            frame.extend((data.len() as u16).to_be_bytes());
        }
        _ => {
            frame.push(0xff);
            frame.extend((data.len() as u64).to_be_bytes());
        }
    }
    let mask = random()?;
    frame.extend(mask);
    frame.extend(data.iter().enumerate().map(|(i, &b)| b ^ mask[i % 4]));
    w.write_all(&frame)
}

fn read(reader: &mut BufReader<Wire>, closing: bool) -> io::Result<Value> {
    let mut message = Vec::new();
    let mut fragment = false;
    loop {
        remaining(reader.get_ref().until)?;
        let mut head = [0; 2];
        reader.read_exact(&mut head)?;
        let fin = head[0] & 128 != 0;
        let op = head[0] & 15;
        let code = head[1] & 127;
        if head[0] & 112 != 0 || head[1] & 128 != 0 || (op >= 8 && (!fin || code > 125)) {
            return Err(Error::other("invalid WebSocket frame"));
        }
        let len = match code {
            126 => {
                let mut b = [0; 2];
                reader.read_exact(&mut b)?;
                u16::from_be_bytes(b) as u64
            }
            127 => {
                let mut b = [0; 8];
                reader.read_exact(&mut b)?;
                u64::from_be_bytes(b)
            }
            _ => u64::from(code),
        };
        if (code == 126 && len < 126) || (code == 127 && len < 65536) || len > BODY as u64 {
            return Err(Error::other("invalid WebSocket frame length"));
        }
        if op >= 8 {
            let mut data = vec![0; len as usize];
            reader.read_exact(&mut data)?;
            match op {
                8 => {
                    if data.len() == 1
                        || (data.len() >= 2
                            && (!matches!(u16::from_be_bytes([data[0],data[1]]),1000..=1003|1007..=1014|3000..=4999)
                                || std::str::from_utf8(&data[2..]).is_err()))
                    {
                        return Err(Error::other("invalid WebSocket close"));
                    }
                    if !closing {
                        send(reader.get_mut(), 8, &data)?;
                    }
                    return Ok(Value::Null);
                }
                9 => send(reader.get_mut(), 10, &data)?,
                10 => (),
                _ => return Err(Error::other("unknown WebSocket control frame")),
            }
            continue;
        }
        if op != u8::from(!fragment) {
            return Err(Error::other("expected WebSocket text or continuation"));
        }
        let offset = message.len();
        if len as usize > BODY - offset {
            return Err(Error::other("WebSocket message too large"));
        }
        message.resize(offset + len as usize, 0);
        reader.read_exact(&mut message[offset..])?;
        fragment = !fin;
        if fin {
            let text =
                String::from_utf8(message).map_err(|_| Error::other("invalid WebSocket UTF-8"))?;
            if !closing {
                return Ok(Value::Text(text.into()));
            }
            message = Vec::new();
        }
    }
}

pub(super) fn exchange(socket: &Socket, op: Op, text: &str, ms: i32) -> io::Result<Value> {
    let until = deadline(ms)?;
    let mut owner = socket.0.borrow_mut();
    let Some(Endpoint::Web(connection)) = &mut owner.0 else {
        return Err(wrong());
    };
    let reader = &mut connection.0;
    reader.get_mut().until = until;
    let result = match op {
        Op::SendText => send(reader.get_mut(), 1, text.as_bytes()).map(|_| Value::Bool(true)),
        Op::ReadText => read(reader, false),
        Op::CloseWeb => send(reader.get_mut(), 8, &1000u16.to_be_bytes())
            .and_then(|_| read(reader, true))
            .map(|_| Value::Bool(true)),
        _ => unreachable!(),
    };
    // An incomplete frame must never be retried as a new message.
    if matches!(result, Err(_) | Ok(Value::Null)) || op == Op::CloseWeb {
        owner.close();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc6455_server_accept_vector() {
        assert_eq!(
            accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
