//! Reading messages: the line a list shows for each, and a whole message as text with its
//! attachments. HTML-only mail is shown as text.

use std::collections::HashSet;

use mail_parser::{AddressList, MessageParser};
use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

/// Availability of a real, non-AI body preview for a message list row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewState {
    /// The preview was not requested or the server did not return one.
    #[default]
    Unavailable,
    /// The message has no usable text body in the bounded prefix that was fetched.
    Empty,
    /// A real body preview is present in [`MessagePreview::text`].
    Available,
    /// The bounded read-only preview fetch failed; the message row itself is still usable.
    Error,
}

/// A real message-body preview shared by terminal and web list clients.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePreview {
    #[serde(default)]
    pub state: PreviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl MessagePreview {
    pub fn available(text: String) -> Self {
        Self {
            state: PreviewState::Available,
            text: Some(text),
        }
    }

    pub fn empty() -> Self {
        Self {
            state: PreviewState::Empty,
            text: None,
        }
    }

    pub fn error() -> Self {
        Self {
            state: PreviewState::Error,
            text: None,
        }
    }
}

/// One line of a message list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub uid: u32,
    /// The sender's name, else address.
    pub from: String,
    pub subject: String,
    /// Unix seconds from the Date header, falling back to IMAP INTERNALDATE when available.
    pub date: i64,
    pub seen: bool,
    pub flagged: bool,
    #[serde(default)]
    pub important: bool,
    #[serde(default)]
    pub category: Option<String>,
    pub answered: bool,
    pub size: u32,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub has_attachments: bool,
    /// Real text extracted from a bounded, read-only message prefix. Old serialized summaries
    /// deserialize as [`PreviewState::Unavailable`].
    #[serde(default)]
    pub preview: MessagePreview,
}

/// Filter criteria for IMAP server-side search and local list filtering.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFilter {
    /// Free-text query matching subject, sender, recipients, or body text.
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub unread_only: bool,
    #[serde(default)]
    pub starred_only: bool,
    #[serde(default)]
    pub has_attachment: bool,
}

impl SearchFilter {
    /// Whether no filter criteria are set.
    pub fn is_empty(&self) -> bool {
        self.query.trim().is_empty()
            && self.from.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.subject.as_deref().is_none_or(|s| s.trim().is_empty())
            && !self.unread_only
            && !self.starred_only
            && !self.has_attachment
    }
}

/// Pure client-side check for whether `summary` matches `filter`.
pub fn matches_summary(summary: &Summary, filter: &SearchFilter) -> bool {
    if filter.unread_only && summary.seen {
        return false;
    }
    if filter.starred_only && !summary.flagged {
        return false;
    }
    if filter.has_attachment && !summary.has_attachments {
        return false;
    }
    if let Some(from) = filter
        .from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !contains_case_insensitive(&summary.from, from) {
            return false;
        }
    }
    if let Some(subject) = filter
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !contains_case_insensitive(&summary.subject, subject) {
            return false;
        }
    }
    let query = filter.query.trim();
    query.is_empty()
        || contains_case_insensitive(&summary.subject, query)
        || contains_case_insensitive(&summary.from, query)
}

fn contains_case_insensitive(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Returns messages in `current` that are unread (`!seen`) and whose UID was not in
/// `previous_uids`, preserving their order in `current`.
pub fn diff_new_unread<'a>(
    previous_uids: &HashSet<u32>,
    current: &'a [Summary],
) -> Vec<&'a Summary> {
    current
        .iter()
        .filter(|summary| !summary.seen && !previous_uids.contains(&summary.uid))
        .collect()
}

/// An address as `Name <addr>`, or the address alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub name: String,
    pub address: String,
}

impl Mailbox {
    pub fn shown(&self) -> String {
        if self.name.is_empty() {
            self.address.clone()
        } else {
            format!("{} <{}>", self.name, self.address)
        }
    }

    /// The name if there is one, else the address.
    pub fn short(&self) -> &str {
        if self.name.is_empty() {
            &self.address
        } else {
            &self.name
        }
    }
}

/// An attachment of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub size: usize,
}

/// A message, read.
#[derive(Debug, Clone, Default)]
pub struct Message {
    pub from: Vec<Mailbox>,
    pub to: Vec<Mailbox>,
    pub cc: Vec<Mailbox>,
    pub bcc: Vec<Mailbox>,
    pub reply_to: Vec<Mailbox>,
    pub subject: String,
    /// The Date header as written (RFC 822 form), empty when missing.
    pub date: String,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// The text body, or the HTML body as text.
    pub text: String,
    pub attachments: Vec<Attachment>,
}

fn mailboxes(list: Option<AddressList>) -> Vec<Mailbox> {
    list.map(|a| {
        a.mailboxes()
            .filter_map(|m| {
                Some(Mailbox {
                    name: m.name().unwrap_or_default().trim().to_string(),
                    address: m.address()?.trim().to_string(),
                })
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Use only top-level envelope headers, even when opening a full message.
pub(crate) fn contact_headers(raw: &[u8]) -> Vec<Mailbox> {
    let Some(m) = MessageParser::default().parse_headers(raw) else {
        return vec![];
    };
    [m.from(), m.reply_to(), m.to(), m.cc()]
        .into_iter()
        .flat_map(mailboxes)
        .take(64)
        .collect()
}

/// Reads a whole message (RFC 5322 bytes).
pub fn parse(raw: &[u8]) -> Message {
    let Some(m) = MessageParser::default().parse(raw) else {
        return Message {
            text: String::from_utf8_lossy(raw).into_owned(),
            ..Message::default()
        };
    };
    let in_reply_to = m
        .in_reply_to()
        .and_then(|l| l.iter().next())
        .map(str::to_string);
    let references: Vec<String> = m
        .references()
        .map(|l| l.iter().map(str::to_string).collect())
        .unwrap_or_default();
    let text = match m.body_text(0) {
        Some(t) => t.into_owned(),
        None => m.body_html(0).map(|h| html_text(&h)).unwrap_or_default(),
    };
    Message {
        from: mailboxes(m.from()),
        to: mailboxes(m.to()),
        cc: mailboxes(m.cc()),
        bcc: mailboxes(m.bcc()),
        reply_to: mailboxes(m.reply_to()),
        subject: m.subject().unwrap_or_default().to_string(),
        date: m.date().map(|d| d.to_rfc822()).unwrap_or_default(),
        message_id: m.message_id().map(str::to_string),
        in_reply_to,
        references,
        text: text.replace("\r\n", "\n"),
        attachments: m
            .attachments()
            .enumerate()
            .map(|(i, part)| Attachment {
                name: part
                    .attachment_name()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("attachment-{}", i + 1)),
                mime: part
                    .content_type()
                    .map(|c| match c.subtype() {
                        Some(sub) => format!("{}/{sub}", c.ctype()),
                        None => c.ctype().to_string(),
                    })
                    .unwrap_or_else(|| "application/octet-stream".into()),
                size: part.decoded_len(),
            })
            .collect(),
    }
}

/// Extracts a compact real-body preview from a bounded RFC 5322 prefix.
///
/// Whitespace is folded for list presentation and only extracted body text is used. The result
/// is bounded at extended grapheme boundaries. HTML is decoded with the same parser as [`parse`]
/// and no remote resources or AI are involved.
pub fn preview(raw: &[u8], _subject: &str) -> MessagePreview {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return MessagePreview::error();
    };
    let body = match parsed.body_text(0) {
        Some(text) => text.into_owned(),
        None => parsed
            .body_html(0)
            .map(|html| html_text(&html))
            .unwrap_or_default(),
    };
    let folded = body.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_GRAPHEMES: usize = 320;
    const MAX_BYTES: usize = 4096;
    let mut preview = String::with_capacity(folded.len().min(MAX_BYTES));
    let mut truncated = false;
    for (index, grapheme) in folded.graphemes(true).enumerate() {
        if index == MAX_GRAPHEMES || preview.len().saturating_add(grapheme.len()) > MAX_BYTES {
            truncated = true;
            break;
        }
        preview.push_str(grapheme);
    }
    if truncated {
        preview.push('…');
    }
    let folded = preview;
    if folded.is_empty() {
        MessagePreview::empty()
    } else {
        MessagePreview::available(folded)
    }
}

/// The bytes of attachment `index` (as [`Message::attachments`] lists them).
pub fn attachment(raw: &[u8], index: usize) -> Option<Vec<u8>> {
    let m = MessageParser::default().parse(raw)?;
    let bytes = m.attachments().nth(index).map(|p| p.decoded().into_owned());
    bytes
}

/// Whether top-level MIME headers indicate the message carries attachments.
fn header_has_attachments(message: &mail_parser::Message<'_>) -> bool {
    if let Some(disposition) = message.content_disposition() {
        if disposition.ctype().eq_ignore_ascii_case("attachment") {
            return true;
        }
    }
    if let Some(content_type) = message.content_type() {
        let ctype = content_type.ctype();
        if ctype.eq_ignore_ascii_case("multipart") {
            return content_type
                .subtype()
                .is_some_and(|sub| sub.eq_ignore_ascii_case("mixed"));
        }
        return !ctype.eq_ignore_ascii_case("text");
    }
    false
}

/// The list line of a message from its header bytes and flags.
pub fn summary(uid: u32, header: &[u8], flags: &[&str], size: u32) -> Summary {
    summary_with_date_fallback(uid, header, flags, size, 0)
}

pub(crate) fn summary_with_date_fallback(
    uid: u32,
    header: &[u8],
    flags: &[&str],
    size: u32,
    date_fallback: i64,
) -> Summary {
    let m = MessageParser::default().parse_headers(header);
    let field = |name: &'static str| {
        std::str::from_utf8(m.as_ref()?.headers().get(name)?.raw_value())
            .ok()
            .map(str::trim)
    };
    let important = field("Importance").is_some_and(|v| v.eq_ignore_ascii_case("high"))
        || field("Priority").is_some_and(|v| v.eq_ignore_ascii_case("urgent"))
        || field("X-Priority")
            .is_some_and(|v| matches!(v.split_whitespace().next(), Some("1" | "2")))
        || flags.iter().any(|s| s.eq_ignore_ascii_case("$Important"));
    let category = field("Keywords")
        .or_else(|| field("X-Category"))
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.chars().filter(|c| !c.is_control()).take(64).collect());
    let (from, subject, date, message_id, in_reply_to, references, has_attachments) = match &m {
        Some(m) => (
            mailboxes(m.from())
                .first()
                .map(|b| b.short().to_string())
                .unwrap_or_default(),
            m.subject().unwrap_or_default().to_string(),
            m.date()
                .filter(|d| {
                    // The parser checks day <= 31, but to_timestamp normalizes e.g. 31 Feb.
                    d.is_valid()
                        && chrono::NaiveDate::from_ymd_opt(
                            d.year.into(),
                            d.month.into(),
                            d.day.into(),
                        )
                        .is_some()
                })
                .map(|d| d.to_timestamp())
                .unwrap_or(date_fallback),
            m.message_id().map(str::to_string),
            m.in_reply_to()
                .and_then(|l| l.iter().next())
                .map(str::to_string),
            m.references()
                .map(|l| l.iter().map(str::to_string).collect())
                .unwrap_or_default(),
            header_has_attachments(m),
        ),
        None => (
            String::new(),
            String::new(),
            date_fallback,
            None,
            None,
            Vec::new(),
            false,
        ),
    };
    let has = |flag: &str| flags.iter().any(|f| f.eq_ignore_ascii_case(flag));
    Summary {
        uid,
        from,
        subject,
        date,
        seen: has("\\Seen"),
        important,
        category,
        flagged: has("\\Flagged"),
        answered: has("\\Answered"),
        size,
        message_id,
        in_reply_to,
        references,
        has_attachments,
        preview: MessagePreview::default(),
    }
}

/// A message's date for a list, in local time: the time for today, month and day with the time
/// this year, the whole date before. Empty for no date (0).
pub fn short_date(date: i64, now: i64) -> String {
    use chrono::{Datelike, Local, TimeZone};
    let (Some(when), Some(today)) = (
        Local.timestamp_opt(date, 0).single(),
        Local.timestamp_opt(now, 0).single(),
    ) else {
        return String::new();
    };
    if date == 0 {
        String::new()
    } else if when.date_naive() == today.date_naive() {
        when.format("%H:%M").to_string()
    } else if when.year() == today.year() {
        when.format("%m-%d %H:%M").to_string()
    } else {
        when.format("%Y-%m-%d").to_string()
    }
}

/// Text of an HTML body: tags dropped, blocks and breaks as new lines, common entities decoded,
/// scripts and styles left out.
pub fn html_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        rest = &rest[lt..];
        let Some(gt) = rest.find('>') else {
            rest = "";
            break;
        };
        let tag = rest[1..gt].trim().to_ascii_lowercase();
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        rest = &rest[gt + 1..];
        if !tag.starts_with('/') && (name == "script" || name == "style") {
            // Skip to the closing tag.
            let close = format!("</{name}");
            let at = rest.to_ascii_lowercase().find(&close).unwrap_or(rest.len());
            rest = &rest[at..];
            continue;
        }
        match name.as_str() {
            "br" | "p" | "div" | "tr" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            | "blockquote" | "table" | "hr" => out.push('\n'),
            _ => {}
        }
    }
    out.push_str(rest);
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    // Lines trimmed of the source's indentation, and no more than one blank line in a row.
    let mut text = String::new();
    let mut blank = 0;
    for line in decoded.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        text.push_str(&line);
        text.push('\n');
    }
    text.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIL: &str = "From: =?UTF-8?B?5byg5LiJ?= <zhang@example.com>\r\n\
        To: me@example.com, Other <other@example.com>\r\n\
        Cc: cc@example.com\r\n\
        Subject: =?UTF-8?Q?Caf=C3=A9_plans?=\r\n\
        Date: Thu, 03 Dec 2026 10:00:00 +0000\r\n\
        Message-ID: <m2@example.com>\r\n\
        References: <m0@example.com> <m1@example.com>\r\n\
        MIME-Version: 1.0\r\n\
        Content-Type: multipart/mixed; boundary=b\r\n\
        \r\n\
        --b\r\n\
        Content-Type: text/plain; charset=utf-8\r\n\
        \r\n\
        See you at noon.\r\n\
        --b\r\n\
        Content-Type: application/pdf; name=menu.pdf\r\n\
        Content-Disposition: attachment; filename=menu.pdf\r\n\
        Content-Transfer-Encoding: base64\r\n\
        \r\n\
        JVBERi0xLjQK\r\n\
        --b--\r\n";

    #[test]
    fn a_message_is_read_with_its_addresses_and_attachments() {
        let m = parse(MAIL.as_bytes());
        assert_eq!(m.from[0].shown(), "张三 <zhang@example.com>");
        assert_eq!(m.to.len(), 2);
        assert_eq!(m.to[1].short(), "Other");
        assert_eq!(m.cc[0].address, "cc@example.com");
        assert_eq!(m.subject, "Café plans");
        assert_eq!(m.message_id.as_deref(), Some("m2@example.com"));
        assert_eq!(m.references, ["m0@example.com", "m1@example.com"]);
        assert_eq!(m.text.trim(), "See you at noon.");
        assert_eq!(
            m.attachments,
            [Attachment {
                name: "menu.pdf".into(),
                mime: "application/pdf".into(),
                size: 9
            }]
        );
        assert_eq!(attachment(MAIL.as_bytes(), 0).unwrap(), b"%PDF-1.4\n");
        assert!(m.date.contains("2026"));
    }

    #[test]
    fn real_previews_handle_plain_encoded_html_mime_empty_and_subject_only() {
        let plain = b"From: a@example.com\r\nSubject: Status\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n  Hello,   \xe4\xb8\x96\xe7\x95\x8c!\r\n";
        assert_eq!(
            preview(plain, "Status"),
            MessagePreview::available("Hello, 世界!".into())
        );

        let encoded = b"Subject: Encoded\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nCaf=C3=A9=20notes\r\n";
        assert_eq!(
            preview(encoded, "Encoded").text.as_deref(),
            Some("Café notes")
        );

        let html = b"Subject: HTML\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><style>x{}</style><p>Hello <b>HTML</b></p><script>bad()</script></html>";
        assert_eq!(preview(html, "HTML").text.as_deref(), Some("Hello HTML"));

        let mime = b"Subject: MIME\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\nUmVhbCBNSU1FIGJvZHk=\r\n--x\r\nContent-Type: text/html\r\n\r\n<p>HTML fallback</p>\r\n--x--\r\n";
        assert_eq!(
            preview(mime, "MIME").text.as_deref(),
            Some("Real MIME body")
        );

        assert_eq!(
            preview(b"Subject: Empty\r\n\r\n", "Empty").state,
            PreviewState::Empty
        );
        assert_eq!(
            preview(b"Subject: Same\r\n\r\nSame\r\n", "Same"),
            MessagePreview::available("Same".into())
        );
        assert_eq!(
            preview(
                b"Subject: Status\r\n\r\nStatus - genuine body details\r\n",
                "Status"
            ),
            MessagePreview::available("Status - genuine body details".into())
        );
    }

    #[test]
    fn real_previews_truncate_only_at_extended_grapheme_boundaries() {
        let combining = format!("{}e\u{301}tail", "a".repeat(319));
        let raw = format!("Subject: S\r\n\r\n{combining}\r\n");
        assert_eq!(
            preview(raw.as_bytes(), "S").text.as_deref(),
            Some(format!("{}e\u{301}…", "a".repeat(319)).as_str())
        );

        let family = "👩‍👩‍👧‍👦";
        let emoji = format!("{}{family}tail", "a".repeat(319));
        let raw = format!("Subject: S\r\n\r\n{emoji}\r\n");
        assert_eq!(
            preview(raw.as_bytes(), "S").text.as_deref(),
            Some(format!("{}{family}…", "a".repeat(319)).as_str())
        );

        let pathological_cluster = format!("a{}", "\u{301}".repeat(10_000));
        let raw = format!("Subject: S\r\n\r\n{pathological_cluster} tail\r\n");
        let text = preview(raw.as_bytes(), "S").text.unwrap();
        assert!(text.len() <= 4099, "preview must remain byte-bounded");
        assert!(text.ends_with('…'));
        assert!(!text.ends_with('\u{301}'), "a cluster must never be split");
    }

    #[test]
    fn summary_preview_is_backward_compatible_in_serde() {
        let old = r#"{"uid":7,"from":"A","subject":"S","date":0,"seen":false,"flagged":false,"answered":false,"size":1}"#;
        let parsed: Summary = serde_json::from_str(old).unwrap();
        assert_eq!(parsed.preview.state, PreviewState::Unavailable);
        let json = serde_json::to_value(&parsed).unwrap();
        assert_eq!(json["preview"]["state"], "unavailable");
    }

    #[test]
    fn invalid_sent_dates_fall_back_without_normalizing_impossible_days() {
        let read = |value: &str| {
            let header = format!("Date: {value}\r\n\r\n");
            summary_with_date_fallback(1, header.as_bytes(), &[], 0, 42).date
        };
        for value in [
            "31 Feb 2026 12:00:00 +0000",
            "29 Feb 2025 12:00:00 +0000",
            "31 Apr 2026 12:00:00 +0000",
            "00 Dec 2026 12:00:00 +0000",
            "01 Dec 2026 25:00:00 +0000",
            "not a date",
        ] {
            assert_eq!(read(value), 42, "{value}");
        }
        assert_eq!(read("29 Feb 2024 00:00:00 +0000"), 1_709_164_800);
        assert_eq!(read("01 Jan 1970 01:00:00 +0100"), 0);
        assert_eq!(read("31 Dec 1969 23:59:59 +0000"), -1);
    }

    #[test]
    fn header_priority_and_category_do_not_require_a_star() {
        let m = summary(
            1,
            b"From: a@b.test\r\nImportance: high\r\nKeywords: Work,Travel\r\n\r\n",
            &[],
            84,
        );
        assert!(m.important && !m.flagged);
        assert_eq!(m.category.as_deref(), Some("Work"));
    }
    #[test]
    fn summaries_come_from_the_header_and_flags() {
        let header = MAIL.split("\r\n\r\n").next().unwrap();
        let s = summary(7, header.as_bytes(), &["\\Seen", "\\Answered"], 1234);
        assert_eq!(s.from, "张三");
        assert_eq!(s.subject, "Café plans");
        assert!(s.seen && s.answered && !s.flagged);
        assert_eq!(s.date, 1_796_292_000);
        assert_eq!(s.message_id.as_deref(), Some("m2@example.com"));
        assert_eq!(s.references, ["m0@example.com", "m1@example.com"]);
        assert!(s.has_attachments);

        let reply_hdr = "From: Bob <bob@example.com>\r\n\
            Subject: Re: Café plans\r\n\
            Message-ID: <m3@example.com>\r\n\
            In-Reply-To: <m2@example.com>\r\n\
            Content-Type: text/plain; charset=utf-8\r\n\r\n";
        let r = summary(8, reply_hdr.as_bytes(), &[], 200);
        assert_eq!(r.in_reply_to.as_deref(), Some("m2@example.com"));
        assert!(!r.has_attachments);
    }

    #[test]
    fn matches_summary_and_unread_diff_work() {
        let s1 = Summary {
            uid: 10,
            from: "Alice".into(),
            subject: "Quarterly Café Report".into(),
            seen: false,
            flagged: true,
            has_attachments: true,
            ..Summary::default()
        };
        let s2 = Summary {
            uid: 11,
            from: "Bob".into(),
            subject: "Lunch".into(),
            seen: true,
            flagged: false,
            has_attachments: false,
            ..Summary::default()
        };
        let s3 = Summary {
            uid: 12,
            from: "Carol".into(),
            subject: "Follow up".into(),
            seen: false,
            flagged: false,
            has_attachments: false,
            ..Summary::default()
        };

        assert!(SearchFilter::default().is_empty());
        assert!(matches_summary(&s1, &SearchFilter::default()));

        let f = SearchFilter {
            query: "café".into(),
            from: Some("ali".into()),
            subject: Some("report".into()),
            unread_only: true,
            starred_only: true,
            has_attachment: true,
        };
        assert!(!f.is_empty());
        assert!(matches_summary(&s1, &f));
        assert!(!matches_summary(&s2, &f));
        assert!(!matches_summary(&s3, &f));

        let roundtrip: SearchFilter =
            serde_json::from_str(&serde_json::to_string(&f).unwrap()).unwrap();
        assert_eq!(roundtrip, f);

        let prev: HashSet<u32> = [10, 11].into_iter().collect();
        let current = [s3.clone(), s2.clone(), s1.clone()];
        let new_unread = diff_new_unread(&prev, &current);
        assert_eq!(new_unread.len(), 1);
        assert_eq!(new_unread[0].uid, 12);
    }

    #[test]
    fn list_dates_are_short_for_recent_mail() {
        let now = 1_796_292_000; // 2026-12-03 10:00 UTC
        assert_eq!(short_date(0, now), "");
        assert_eq!(short_date(now, now).len(), 5, "today: the time");
        assert_eq!(short_date(now - 30 * 86_400, now).len(), 11, "this year");
        assert_eq!(
            short_date(now - 400 * 86_400, now).len(),
            10,
            "before: the date"
        );
    }

    #[test]
    fn html_is_shown_as_text() {
        let html = "<html><head><style>p{color:red}</style></head><body>\
            <p>Hello&nbsp;<b>there</b></p><p>a &lt; b &amp; c</p>\
            <script>alert(1)</script><div>bye</div></body></html>";
        // A blank line between paragraphs.
        assert_eq!(html_text(html), "Hello there\n\na < b & c\n\nbye");
        let only_html = "Content-Type: text/html\r\n\r\n<p>Hi</p><p>Two</p>";
        assert_eq!(parse(only_html.as_bytes()).text.trim(), "Hi\nTwo");
    }
}
