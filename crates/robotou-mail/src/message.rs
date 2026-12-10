//! Reading messages: the line a list shows for each, and a whole message as text with its
//! attachments. HTML-only mail is shown as text.

use std::collections::HashSet;

use mail_parser::{AddressList, MessageParser};
use serde::{Deserialize, Serialize};

/// One line of a message list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub uid: u32,
    /// The sender's name, else address.
    pub from: String,
    pub subject: String,
    /// Unix seconds from the Date header; 0 when it has none.
    pub date: i64,
    pub seen: bool,
    pub flagged: bool,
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
    let m = MessageParser::default().parse_headers(header);
    let (from, subject, date, message_id, in_reply_to, references, has_attachments) = match &m {
        Some(m) => (
            mailboxes(m.from())
                .first()
                .map(|b| b.short().to_string())
                .unwrap_or_default(),
            m.subject().unwrap_or_default().to_string(),
            m.date().map(|d| d.to_timestamp()).unwrap_or(0),
            m.message_id().map(str::to_string),
            m.in_reply_to()
                .and_then(|l| l.iter().next())
                .map(str::to_string),
            m.references()
                .map(|l| l.iter().map(str::to_string).collect())
                .unwrap_or_default(),
            header_has_attachments(m),
        ),
        None => Default::default(),
    };
    let has = |flag: &str| flags.iter().any(|f| f.eq_ignore_ascii_case(flag));
    Summary {
        uid,
        from,
        subject,
        date,
        seen: has("\\Seen"),
        flagged: has("\\Flagged"),
        answered: has("\\Answered"),
        size,
        message_id,
        in_reply_to,
        references,
        has_attachments,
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
