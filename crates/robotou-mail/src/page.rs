//! Extract message HTML and embed MIME pictures for the local reader.

pub mod images;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use mail_parser::MessageParser;

/// Check the body type without expanding or re-encoding embedded pictures.
pub fn has_html(raw: &[u8]) -> bool {
    MessageParser::default().parse(raw).is_some_and(|m| {
        m.html_body().any(|p| {
            p.content_type().is_some_and(|c| {
                c.ctype().eq_ignore_ascii_case("text")
                    && c.subtype().is_some_and(|s| s.eq_ignore_ascii_case("html"))
            })
        })
    })
}

/// The message's HTML with its own pictures (`cid:`) in it; None when it is text only.
pub fn html(raw: &[u8]) -> Option<String> {
    html_with_limit(raw, usize::MAX)
}

/// Bound the expanded message before allocating repeated inline images.
pub fn html_with_limit(raw: &[u8], limit: usize) -> Option<String> {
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
    let mut html = String::new();
    for body in m.html_bodies() {
        if body.len() > limit.saturating_sub(html.len()) {
            return None;
        }
        html.push_str(&body);
    }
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
            let bytes = part.decoded();
            let prefix = format!("data:image/{subtype};base64,");
            let length = prefix
                .len()
                .checked_add(base64::encoded_len(bytes.len(), true)?)?;
            if length > limit {
                return None;
            }
            let mut data = prefix;
            STANDARD.encode_string(bytes, &mut data);
            for name in names {
                let count = html.matches(&name).count();
                if count == 0 {
                    continue;
                }
                let extra = length.saturating_sub(name.len()).checked_mul(count)?;
                if extra > limit - html.len() {
                    return None;
                }
                html = html.replace(&name, &data);
            }
        }
    }
    Some(html)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIL: &str = "Content-Type: multipart/related; boundary=b\r\n\r\n\
        --b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
        <p>caf\u{e9}</p><img src=\"cid:pic@x\"><img src=\"https://example.com/t.gif\">\r\n\
        --b\r\nContent-Type: image/png\r\nContent-ID: <pic@x>\r\n\
        Content-Transfer-Encoding: base64\r\n\r\naGk=\r\n--b--\r\n";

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
    fn inline_body_budget_includes_repeated_images() {
        let raw = MAIL.replace("cid:pic@x", "cid:pic@x cid:pic%40x");
        assert!(has_html(raw.as_bytes()));
        assert!(!has_html(b"Subject: Hello\r\n\r\nText only"));
        let page = html(raw.as_bytes()).unwrap();
        assert_eq!(page.matches("data:image/png").count(), 2);
        assert!(html_with_limit(raw.as_bytes(), page.len() - 1).is_none());
        assert_eq!(html_with_limit(raw.as_bytes(), page.len()), Some(page));
    }
}
