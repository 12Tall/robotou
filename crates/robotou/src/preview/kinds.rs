use std::fs::File;
use std::io::Read;
use std::path::Path;

use robotou_core::t;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Html,
    Pdf,
    Office,
    Archive,
    Image,
    Text,
    Binary,
}

pub fn previews_on_open(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut bytes = [0; 64 * 1024];
    let Ok(n) = file.read(&mut bytes) else {
        return false;
    };
    let sample = &bytes[..n];
    if has_preview_signature(path, sample) {
        return true;
    }
    match robotou_editor::buffer::read_text(path, robotou_editor::buffer::MAX_FILE_BYTES) {
        Ok(_) | Err(robotou_editor::buffer::OpenError::TooLarge) => false,
        Err(robotou_editor::buffer::OpenError::NotUtf8) => true,
        Err(robotou_editor::buffer::OpenError::Io(_)) => false,
    }
}

fn has_preview_signature(path: &Path, bytes: &[u8]) -> bool {
    if bytes.starts_with(b"%PDF-") {
        return true;
    }
    if image_signature(bytes) {
        return true;
    }
    if bytes.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
        return matches!(kind_from_extension(path), Some(Kind::Office));
    }
    if bytes.starts_with(b"PK\x03\x04") {
        return matches!(
            kind_from_extension(path),
            Some(Kind::Office | Kind::Archive)
        );
    }
    if bytes.starts_with(&[0x1f, 0x8b])
        || bytes.starts_with(b"BZh")
        || bytes.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0])
        || bytes.get(257..262) == Some(b"ustar")
    {
        return matches!(kind_from_extension(path), Some(Kind::Archive));
    }
    false
}

pub(super) fn extension(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    for suffix in ["tar.gz", "tar.bz2", "tar.xz"] {
        if name.ends_with(suffix) {
            return suffix.into();
        }
    }
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn kind_from_extension(path: &Path) -> Option<Kind> {
    Some(match extension(path).as_str() {
        "html" | "htm" | "xhtml" => Kind::Html,
        "pdf" => Kind::Pdf,
        "docx" | "doc" | "odt" | "rtf" | "xlsx" | "xls" | "ods" | "pptx" | "ppt" | "odp" => {
            Kind::Office
        }
        "zip" | "jar" | "tar" | "tgz" | "tbz" | "tbz2" | "txz" | "tar.gz" | "tar.bz2"
        | "tar.xz" => Kind::Archive,
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "tiff" | "tif" => Kind::Image,
        _ => return None,
    })
}

pub(super) fn detect(path: &Path, bytes: &[u8]) -> Kind {
    let ext = extension(path);
    if matches!(ext.as_str(), "html" | "htm" | "xhtml")
        || bytes
            .iter()
            .copied()
            .skip_while(u8::is_ascii_whitespace)
            .take(15)
            .collect::<Vec<_>>()
            .to_ascii_lowercase()
            .starts_with(b"<!doctype html")
    {
        Kind::Html
    } else if ext == "pdf" || bytes.starts_with(b"%PDF-") {
        Kind::Pdf
    } else if let Some(kind) = kind_from_extension(path) {
        kind
    } else if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
        Kind::Text
    } else {
        Kind::Binary
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (offset, row) in bytes
        .iter()
        .take(256)
        .collect::<Vec<_>>()
        .chunks(16)
        .enumerate()
    {
        out.push_str(&format!("{:08x}  ", offset * 16));
        for byte in row {
            out.push_str(&format!("{byte:02x} "));
        }
        out.push('\n');
    }
    out
}

fn image_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"BM")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
        || bytes.starts_with(b"\x00\x00\x01\x00")
        || bytes.starts_with(b"II*\0")
        || bytes.starts_with(b"MM\0*")
}

pub(super) fn image_name(bytes: &[u8], ext: &str) -> String {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        t!("PNG image")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        t!("GIF image")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        t!("JPEG image")
    } else if bytes.starts_with(b"BM") {
        t!("BMP image")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        t!("WebP image")
    } else if bytes.starts_with(b"\x00\x00\x01\x00") || ext == "ico" {
        t!("ICO image")
    } else if bytes.starts_with(b"II*\0")
        || bytes.starts_with(b"MM\0*")
        || matches!(ext, "tif" | "tiff")
    {
        t!("TIFF image")
    } else {
        t!("image")
    }
}

pub(super) fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() >= 24 {
        return Some((be32(&bytes[16..20]), be32(&bytes[20..24])));
    }
    if (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) && bytes.len() >= 10 {
        return Some((
            u32::from(le16(&bytes[6..8])),
            u32::from(le16(&bytes[8..10])),
        ));
    }
    if bytes.starts_with(b"BM") && bytes.len() >= 26 {
        return Some((le32(&bytes[18..22]), le32(&bytes[22..26])));
    }
    if bytes.starts_with(b"RIFF")
        && bytes.get(8..12) == Some(b"WEBP")
        && bytes.get(12..16) == Some(b"VP8X")
        && bytes.len() >= 30
    {
        let one = |at| {
            u32::from(bytes[at])
                | (u32::from(bytes[at + 1]) << 8)
                | (u32::from(bytes[at + 2]) << 16)
        };
        return Some((one(24) + 1, one(27) + 1));
    }
    jpeg_size(bytes)
}

fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut at = 2;
    while at + 9 < bytes.len() {
        if bytes[at] != 0xff {
            at += 1;
            continue;
        }
        let marker = bytes[at + 1];
        at += 2;
        if matches!(marker, 0xd8 | 0xd9) {
            continue;
        }
        if at + 2 > bytes.len() {
            break;
        }
        let len = usize::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]));
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf)
            && at + 7 < bytes.len()
        {
            return Some((
                u32::from(u16::from_be_bytes([bytes[at + 5], bytes[at + 6]])),
                u32::from(u16::from_be_bytes([bytes[at + 3], bytes[at + 4]])),
            ));
        }
        if len < 2 {
            break;
        }
        at += len;
    }
    None
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap_or_default())
}
fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().unwrap_or_default())
}
fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes.try_into().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn image_headers_are_read_without_a_tool() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&[0; 8]);
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&200u32.to_be_bytes());
        assert_eq!(image_size(&png), Some((320, 200)));
    }

    #[test]
    fn a_utf8_sample_ending_inside_a_character_still_opens_in_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unicode.txt");
        fs::write(&path, "界".repeat(3000)).unwrap();
        assert!(!previews_on_open(&path));
    }

    #[test]
    fn binary_and_signed_document_files_open_as_previews() {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("paper.pdf", b"%PDF-1.4\n".as_slice()),
            ("sheet.xlsx", b"PK\x03\x04".as_slice()),
            ("picture.png", b"\x89PNG\r\n\x1a\n".as_slice()),
            ("data.bin", b"\xff\xfe\0".as_slice()),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            assert!(previews_on_open(&path), "{name}");
        }
    }
}
