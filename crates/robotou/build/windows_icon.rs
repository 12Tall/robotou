use std::io;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconEntry {
    pub width: u8,
    pub height: u8,
    pub colors: u8,
    pub planes: u16,
    pub bit_count: u16,
    pub offset: usize,
    pub length: usize,
}

pub fn parse_ico(bytes: &[u8]) -> io::Result<Vec<IconEntry>> {
    if bytes.len() < 6 || word(bytes, 0)? != 0 || word(bytes, 2)? != 1 {
        return Err(invalid("not a Windows icon file"));
    }
    let count = word(bytes, 4)? as usize;
    if count == 0 || bytes.len() < 6 + count * 16 {
        return Err(invalid("icon directory is truncated"));
    }
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let at = 6 + index * 16;
        let length = dword(bytes, at + 8)? as usize;
        let offset = dword(bytes, at + 12)? as usize;
        if offset
            .checked_add(length)
            .is_none_or(|end| end > bytes.len())
        {
            return Err(invalid("icon image is outside the file"));
        }
        entries.push(IconEntry {
            width: bytes[at],
            height: bytes[at + 1],
            colors: bytes[at + 2],
            planes: word(bytes, at + 4)?,
            bit_count: word(bytes, at + 6)?,
            offset,
            length,
        });
    }
    Ok(entries)
}

pub fn make_res(ico: &[u8]) -> io::Result<Vec<u8>> {
    let entries = parse_ico(ico)?;
    if entries.len() > u16::MAX as usize {
        return Err(invalid("too many icon images"));
    }
    let mut output = Vec::new();
    resource(&mut output, 0, 0, &[]);
    for (index, entry) in entries.iter().enumerate() {
        resource(
            &mut output,
            RT_ICON,
            u16::try_from(index + 1).map_err(|_| invalid("too many icon images"))?,
            &ico[entry.offset..entry.offset + entry.length],
        );
    }

    let mut group = Vec::with_capacity(6 + entries.len() * 14);
    push_word(&mut group, 0);
    push_word(&mut group, 1);
    push_word(&mut group, entries.len() as u16);
    for (index, entry) in entries.iter().enumerate() {
        group.extend_from_slice(&[entry.width, entry.height, entry.colors, 0]);
        push_word(&mut group, entry.planes);
        push_word(&mut group, entry.bit_count);
        push_dword(&mut group, entry.length as u32);
        push_word(&mut group, (index + 1) as u16);
    }
    resource(&mut output, RT_GROUP_ICON, 1, &group);
    Ok(output)
}

fn resource(output: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    align(output);
    push_dword(output, data.len() as u32);
    push_dword(output, 32);
    push_word(output, 0xffff);
    push_word(output, kind);
    push_word(output, 0xffff);
    push_word(output, id);
    push_dword(output, 0); // data version
    let flags = if kind == 0 && id == 0 { 0 } else { 0x1030 };
    push_word(output, flags); // moveable, pure, discardable
    push_word(output, 0); // neutral language
    push_dword(output, 0); // version
    push_dword(output, 0); // characteristics
    output.extend_from_slice(data);
    align(output);
}

fn align(output: &mut Vec<u8>) {
    while !output.len().is_multiple_of(4) {
        output.push(0);
    }
}

fn word(bytes: &[u8], at: usize) -> io::Result<u16> {
    let bytes = bytes
        .get(at..at + 2)
        .ok_or_else(|| invalid("unexpected end of icon"))?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn dword(bytes: &[u8], at: usize) -> io::Result<u32> {
    let bytes = bytes
        .get(at..at + 4)
        .ok_or_else(|| invalid("unexpected end of icon"))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn push_word(output: &mut Vec<u8>, value: u16) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn push_dword(output: &mut Vec<u8>, value: u32) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ICO: &[u8] = include_bytes!("../../robotou-core/assets/robotou.ico");

    #[derive(Debug, PartialEq, Eq)]
    struct ResEntry {
        kind: u16,
        id: u16,
        data_at: usize,
        data_len: usize,
    }

    fn res_entries(bytes: &[u8]) -> Vec<ResEntry> {
        let mut at = 0;
        let mut entries = Vec::new();
        while at < bytes.len() {
            assert!(at.is_multiple_of(4));
            let data_len = dword(bytes, at).unwrap() as usize;
            let header_len = dword(bytes, at + 4).unwrap() as usize;
            assert_eq!(header_len, 32);
            assert_eq!(word(bytes, at + 8).unwrap(), 0xffff);
            let kind = word(bytes, at + 10).unwrap();
            assert_eq!(word(bytes, at + 12).unwrap(), 0xffff);
            let id = word(bytes, at + 14).unwrap();
            let data_at = at + header_len;
            assert!(data_at + data_len <= bytes.len());
            entries.push(ResEntry {
                kind,
                id,
                data_at,
                data_len,
            });
            at = (data_at + data_len + 3) & !3;
        }
        entries
    }

    #[test]
    fn ico_images_are_bounded() {
        let entries = parse_ico(ICO).unwrap();
        assert!(entries.len() >= 3);
        assert!(entries.iter().all(|entry| entry.length > 8));
        assert!(entries
            .iter()
            .any(|entry| entry.width == 16 && entry.height == 16));
    }

    #[test]
    fn res_has_null_icons_and_group_one_on_aligned_boundaries() {
        let icons = parse_ico(ICO).unwrap();
        let res = make_res(ICO).unwrap();
        let entries = res_entries(&res);
        assert_eq!(
            (entries[0].kind, entries[0].id, entries[0].data_len),
            (0, 0, 0)
        );
        assert_eq!(entries.len(), icons.len() + 2);
        for (index, entry) in entries[1..=icons.len()].iter().enumerate() {
            assert_eq!((entry.kind, entry.id), (RT_ICON, (index + 1) as u16));
            assert_eq!(entry.data_len, icons[index].length);
        }
        let group = entries.last().unwrap();
        assert_eq!((group.kind, group.id), (RT_GROUP_ICON, 1));
        assert_eq!(word(&res, group.data_at + 4).unwrap() as usize, icons.len());
        for index in 0..icons.len() {
            assert_eq!(
                word(&res, group.data_at + 6 + index * 14 + 12).unwrap(),
                (index + 1) as u16
            );
        }
    }
}
