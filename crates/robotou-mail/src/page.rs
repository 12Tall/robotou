//! A message's HTML for the system's browser: given out on a loopback port for a short while, so
//! that nothing of it is written to disk.
//!
//! Mail is written by strangers. The page gets no scripts, no forms and an origin of its own, and
//! pictures from the network only when asked for: fetching one tells the sender that the message
//! was read.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use mail_parser::MessageParser;

/// How long the page can be loaded (and loaded again).
const SERVED: Duration = Duration::from_secs(2 * 60);

/// The message's HTML with its own pictures (`cid:`) in it; None when it is text only.
pub fn html(raw: &[u8]) -> Option<String> {
    let m = MessageParser::default().parse(raw)?;
    let is = |part: &mail_parser::MessagePart, ctype: &str, subtype: Option<&str>| {
        part.content_type().is_some_and(|c| {
            c.ctype().eq_ignore_ascii_case(ctype)
                && subtype.is_none_or(|s| c.subtype().is_some_and(|t| t.eq_ignore_ascii_case(s)))
        })
    };
    if !m.html_body().any(|p| is(&p, "text", Some("html"))) {
        return None;
    }
    let mut html: String = m.html_bodies().collect();
    for part in m.parts().filter(|p| is(p, "image", None)) {
        let Some(id) = part.content_id() else {
            continue;
        };
        let id = id.trim_matches(['<', '>']);
        let subtype = part
            .content_type()
            .and_then(|c| c.subtype().map(str::to_string))
            .unwrap_or_default();
        let plain = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
        if id.is_empty() || !subtype.chars().all(plain) {
            continue;
        }
        let names = [
            format!("cid:{id}"),
            format!("cid:{}", id.replace('@', "%40")),
        ];
        if names.iter().any(|n| html.contains(n)) {
            let data = format!(
                "data:image/{subtype};base64,{}",
                STANDARD.encode(part.decoded())
            );
            for name in names {
                html = html.replace(&name, &data);
            }
        }
    }
    Some(html)
}

/// Gives `html` out for two minutes; returns its address, which cannot be guessed.
/// `pictures`: whether the page may fetch pictures from the network.
pub fn serve(html: &str, pictures: bool) -> std::io::Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let path = format!("/{}", crate::oauth::random_text(24));
    let url = format!("http://{}{path}", listener.local_addr()?);
    // Links open in a tab of their own.
    let body = format!("<!DOCTYPE html><base target=\"_blank\">{html}");
    let from = if pictures {
        "data: https: http:"
    } else {
        "data:"
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; img-src {from}; \
         form-action 'none'; frame-ancestors 'none'; \
         sandbox allow-popups allow-popups-to-escape-sandbox\r\n\
         Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
         X-DNS-Prefetch-Control: off\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let page = Arc::new((path, head + &body));
    std::thread::spawn(move || {
        let end = Instant::now() + SERVED;
        while Instant::now() < end {
            match listener.accept() {
                // A thread each: browsers also open connections they do not use.
                Ok((stream, _)) => {
                    let page = page.clone();
                    std::thread::spawn(move || {
                        let _ = answer(stream, &page.0, &page.1);
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    });
    Ok(url)
}

fn answer(stream: TcpStream, path: &str, page: &str) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new((&stream).take(64 * 1024));
    let mut first = String::new();
    reader.read_line(&mut first)?;
    // The rest of the request, so that closing does not cut the answer off.
    let mut line = String::new();
    while reader.read_line(&mut line)? > 2 {
        line.clear();
    }
    let mut words = first.split_whitespace();
    let asked = words.next() == Some("GET") && words.next() == Some(path);
    let mut out = &stream;
    out.write_all(if asked {
        page.as_bytes()
    } else {
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    })?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIL: &str = "Content-Type: multipart/related; boundary=b\r\n\r\n\
        --b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
        <p>caf\u{e9}</p><img src=\"cid:pic@x\"><img src=\"https://example.com/t.gif\">\r\n\
        --b\r\nContent-Type: image/png\r\nContent-ID: <pic@x>\r\n\
        Content-Transfer-Encoding: base64\r\n\r\naGk=\r\n--b--\r\n";

    fn get(url: &str) -> String {
        let (host, path) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let mut s = TcpStream::connect(host).unwrap();
        write!(s, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut text = String::new();
        s.read_to_string(&mut text).unwrap();
        text
    }

    #[test]
    fn html_holds_its_own_pictures_and_text_mail_has_none() {
        let page = html(MAIL.as_bytes()).unwrap();
        assert!(page.contains("caf\u{e9}"), "{page}");
        assert!(
            page.contains("src=\"data:image/png;base64,aGk=\""),
            "{page}"
        );
        assert!(html(b"Subject: x\r\n\r\njust text\r\n").is_none());
    }

    #[test]
    fn the_page_is_only_at_its_address_and_fetches_nothing_unasked() {
        // A connection that never asks does not hold the page up.
        let url = serve("<p>hello</p>", false).unwrap();
        let host = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap()
            .0;
        let _idle = TcpStream::connect(host).unwrap();
        for _ in 0..2 {
            let page = get(&url);
            assert!(page.starts_with("HTTP/1.1 200"), "{page}");
            assert!(page.ends_with("<p>hello</p>"), "{page}");
            assert!(page.contains("default-src 'none'"), "{page}");
            assert!(page.contains("img-src data:;"), "{page}");
            assert!(!page.contains("allow-scripts"), "{page}");
        }
        assert!(get(&format!("http://{host}/")).starts_with("HTTP/1.1 404"));
        let page = get(&serve("x", true).unwrap());
        assert!(page.contains("img-src data: https: http:;"), "{page}");
    }
}
