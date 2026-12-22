//! The Windows companion receives the same bounded frames as the GTK companion.
//! No host paths, local file URLs, listening sockets or persistent document files.
use std::io::{self, BufRead, Read};
use std::path::Path;

use super::{media, FILE_LIMIT};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    name: String,
    mime: String,
    size: u64,
}

pub(super) struct Document {
    pub name: String,
    pub url: String,
    pub content: Vec<u8>,
    pub mime: &'static str,
}

impl Document {
    pub fn read(input: &mut impl BufRead, sequence: u64) -> io::Result<Option<Self>> {
        let mut line = Vec::new();
        if input.take(8193).read_until(b'\n', &mut line)? == 0 {
            return Ok(None);
        }
        if line.len() > 8192 || !line.ends_with(b"\n") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let Header { name, mime, size } = serde_json::from_slice(&line)?;
        let kind = media(Path::new(&name)).map_err(|_| io::ErrorKind::InvalidData)?;
        if mime != kind || size > FILE_LIMIT || name.contains(['/', '\\']) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut content = vec![0; size as usize];
        input.read_exact(&mut content)?;
        let ext = match kind {
            "text/html" => "html",
            "application/pdf" => "pdf",
            _ => "image",
        };
        Ok(Some(Self {
            name: name.chars().filter(|c| !c.is_control()).collect(),
            url: format!("https://preview.invalid/{sequence}/document.{ext}"),
            content,
            mime: kind,
        }))
    }

    pub fn headers(&self) -> String {
        let mut headers = format!(
            "Content-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Disposition: inline\r\n",
            if self.mime == "text/html" {"text/html; charset=utf-8"} else {self.mime}, self.content.len()
        );
        if self.mime == "text/html" {
            headers.push_str("Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; base-uri 'none'; form-action 'none'; sandbox\r\n");
        }
        headers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    fn frame(name: &str, mime: &str, data: &[u8]) -> Vec<u8> {
        let header = serde_json::json!({"name": name, "mime": mime, "size": data.len()});
        let mut bytes = format!("{header}\n").into_bytes();
        bytes.extend(data);
        bytes
    }

    #[test]
    fn fragmented_html_image_and_pdf_frames_stay_separate() {
        let bytes = [
            frame("文稿\n.htm", "text/html", b"<p>draft</p>"),
            frame("a.JPG", "image/jpeg", b"\xff\xd8\n\0"),
            frame("a.pdf", "application/pdf", b"%PDF-1.7"),
        ]
        .concat();
        let mut input = BufReader::with_capacity(1, Cursor::new(bytes));
        let html = Document::read(&mut input, 1).unwrap().unwrap();
        assert_eq!(html.name, "文稿.htm");
        assert_eq!(html.mime, "text/html");
        assert_eq!(html.content, b"<p>draft</p>");
        assert!(html.headers().contains("default-src 'none'"));
        assert!(html.headers().contains("form-action 'none'"));
        assert!(!html.headers().contains("文稿"));
        let image = Document::read(&mut input, 2).unwrap().unwrap();
        assert_eq!(image.content, b"\xff\xd8\n\0");
        assert_ne!(image.url, html.url);
        let pdf = Document::read(&mut input, 3).unwrap().unwrap();
        assert_eq!(pdf.content, b"%PDF-1.7");
        assert!(pdf.headers().contains("Content-Type: application/pdf\r\n"));
        assert!(pdf.headers().contains("Cache-Control: no-store"));
        assert!(Document::read(&mut input, 4).unwrap().is_none());
    }

    #[test]
    fn bad_metadata_or_incomplete_frames_are_refused() {
        for bytes in [
            frame("../a.pdf", "application/pdf", b""),
            frame("a.png", "text/html", b""),
            frame("a.htm", "text/html\r\nX: bad", b""),
            frame("a.zip", "application/zip", b""),
            b"{\"name\":\"a.png\",\"size\":16777217,\"mime\":\"image/png\"}\n".to_vec(),
            b"{\"name\":\"a.png\",\"size\":1,\"mime\":\"image/png\"}\n".to_vec(),
            vec![b'a'; 8193],
        ] {
            assert!(Document::read(&mut bytes.as_slice(), 7).is_err());
        }
    }
}
