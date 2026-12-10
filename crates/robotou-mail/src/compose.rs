//! Writing messages: a draft (new, reply, reply to all, forward) and the RFC 5322 bytes it is
//! sent as.

use std::path::PathBuf;

use mail_builder::headers::address::Address as BuildAddress;
use mail_builder::headers::message_id::MessageId;
use mail_builder::headers::text::Text as BuildText;
use mail_builder::MessageBuilder;

use crate::message::{Mailbox, Message};

/// An in-memory attachment preserved across draft edits or uploaded without a disk file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachmentData {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// A message being written. Address fields are as typed: `a@b.c, Name <d@e.f>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    pub attachments: Vec<PathBuf>,
    /// Existing or in-memory attachments preserved alongside disk `attachments`.
    pub inline_attachments: Vec<AttachmentData>,
    /// The Message-ID answered, for replies.
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ComposeError {
    #[error("no recipient: fill in To")]
    NoRecipient,
    #[error("not an address: {0}")]
    BadAddress(String),
    #[error("cannot attach {0}: {1}")]
    Attachment(String, String),
}

/// The addresses of a typed list (`,` or `;` between them), each `addr` or `Name <addr>`.
pub fn parse_addresses(text: &str) -> Result<Vec<Mailbox>, ComposeError> {
    let mut out = Vec::new();
    for part in split_addresses(text) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (name, address) = match (part.rfind('<'), part.ends_with('>')) {
            (Some(lt), true) => (
                part[..lt].trim().trim_matches('"').trim(),
                part[lt + 1..part.len() - 1].trim(),
            ),
            _ => ("", part),
        };
        let valid = address
            .split_once('@')
            .is_some_and(|(user, host)| !user.is_empty() && host.contains('.'))
            && !address.contains(char::is_whitespace);
        if !valid {
            return Err(ComposeError::BadAddress(part.to_string()));
        }
        out.push(Mailbox {
            name: name.to_string(),
            address: address.to_string(),
        });
    }
    Ok(out)
}

/// Splits at `,` and `;` outside quotes (a name may hold a comma: `"Doe, Jane" <j@d.e>`).
fn split_addresses(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut quoted = false;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' | ';' if !quoted => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

fn joined(list: &[Mailbox]) -> String {
    list.iter()
        .map(Mailbox::shown)
        .collect::<Vec<_>>()
        .join(", ")
}

fn with_prefix(prefix: &str, subject: &str) -> String {
    let lower = subject.trim_start().to_ascii_lowercase();
    if lower.starts_with(&prefix.to_ascii_lowercase()) {
        subject.to_string()
    } else {
        format!("{prefix} {subject}")
    }
}

fn quoted(original: &Message) -> String {
    let who = original
        .from
        .first()
        .map(Mailbox::shown)
        .unwrap_or_default();
    let mut out = format!("\n\nOn {}, {who} wrote:\n", original.date);
    for line in original.text.lines() {
        if line.starts_with('>') {
            out.push('>');
        } else {
            out.push_str("> ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

impl Draft {
    /// A reply to the sender (or the Reply-To), or with `all`, to everyone else too but `me`.
    pub fn reply(original: &Message, me: &str, all: bool) -> Self {
        let to = if original.reply_to.is_empty() {
            original.from.clone()
        } else {
            original.reply_to.clone()
        };
        let mut cc = Vec::new();
        if all {
            for m in original.to.iter().chain(&original.cc) {
                let taken = |x: &Mailbox| x.address.eq_ignore_ascii_case(&m.address);
                if !m.address.eq_ignore_ascii_case(me)
                    && !to.iter().any(taken)
                    && !cc.iter().any(taken)
                {
                    cc.push(m.clone());
                }
            }
        }
        let mut references = original.references.clone();
        if let Some(id) = &original.message_id {
            references.push(id.clone());
        }
        Self {
            to: joined(&to),
            cc: joined(&cc),
            bcc: String::new(),
            subject: with_prefix("Re:", &original.subject),
            body: quoted(original),
            attachments: Vec::new(),
            inline_attachments: Vec::new(),
            in_reply_to: original.message_id.clone(),
            references,
        }
    }

    /// A forward of `original`: its text below a short header, no recipients yet.
    pub fn forward(original: &Message) -> Self {
        let mut body = String::from("\n\n---------- Forwarded message ----------\n");
        let from = original
            .from
            .first()
            .map(Mailbox::shown)
            .unwrap_or_default();
        body.push_str(&format!("From: {from}\n"));
        body.push_str(&format!("Date: {}\n", original.date));
        body.push_str(&format!("Subject: {}\n", original.subject));
        body.push_str(&format!("To: {}\n", joined(&original.to)));
        if !original.cc.is_empty() {
            body.push_str(&format!("Cc: {}\n", joined(&original.cc)));
        }
        body.push('\n');
        body.push_str(&original.text);
        Self {
            subject: with_prefix("Fwd:", &original.subject),
            body,
            ..Self::default()
        }
    }

    /// Every recipient's address (To, Cc and Bcc), for the SMTP envelope.
    pub fn recipients(&self) -> Result<Vec<String>, ComposeError> {
        let mut all = Vec::new();
        for field in [&self.to, &self.cc, &self.bcc] {
            all.extend(parse_addresses(field)?.into_iter().map(|m| m.address));
        }
        if all.is_empty() {
            return Err(ComposeError::NoRecipient);
        }
        Ok(all)
    }

    /// The message as sent: Bcc is left out of the headers.
    pub fn build(&self, from_name: &str, from_address: &str) -> Result<Vec<u8>, ComposeError> {
        self.recipients()?;
        self.build_inner(from_name, from_address, false)
    }

    /// The draft as saved to an IMAP Drafts folder: tolerates missing or incomplete recipients,
    /// empty subject/body, and preserves Bcc headers so reopening the draft restores every field.
    pub fn build_draft(
        &self,
        from_name: &str,
        from_address: &str,
    ) -> Result<Vec<u8>, ComposeError> {
        self.build_inner(from_name, from_address, true)
    }

    fn build_inner(
        &self,
        from_name: &str,
        from_address: &str,
        lenient_draft: bool,
    ) -> Result<Vec<u8>, ComposeError> {
        let list = |text: &str| -> Result<Option<BuildAddress<'static>>, ComposeError> {
            let boxes = parse_addresses(text)?;
            if boxes.is_empty() {
                return Ok(None);
            }
            Ok(Some(BuildAddress::new_list(
                boxes
                    .into_iter()
                    .map(|m| {
                        if m.name.is_empty() {
                            BuildAddress::new_address(None::<String>, m.address)
                        } else {
                            BuildAddress::new_address(Some(m.name), m.address)
                        }
                    })
                    .collect(),
            )))
        };
        let from_name = from_name.trim();
        let from_address = from_address.trim();
        let mut builder = MessageBuilder::new()
            .subject(self.subject.clone())
            .text_body(self.body.replace("\r\n", "\n"));
        if !from_address.is_empty() {
            builder = builder.from(if from_name.is_empty() {
                BuildAddress::new_address(None::<String>, from_address.to_string())
            } else {
                BuildAddress::new_address(Some(from_name.to_string()), from_address.to_string())
            });
        }
        if lenient_draft {
            for (header, raw_field) in [("To", &self.to), ("Cc", &self.cc), ("Bcc", &self.bcc)] {
                let trimmed = raw_field.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match list(trimmed) {
                    Ok(Some(addrs)) => {
                        builder = builder.header(header, addrs);
                    }
                    Ok(None) => {}
                    Err(_) => {
                        builder = builder.header(header, BuildText::new(trimmed.to_string()));
                    }
                }
            }
        } else {
            if let Some(to) = list(&self.to)? {
                builder = builder.to(to);
            }
            if let Some(cc) = list(&self.cc)? {
                builder = builder.cc(cc);
            }
        }
        if let Some(id) = &self.in_reply_to {
            builder = builder.in_reply_to(MessageId::new(id.clone()));
        }
        if !self.references.is_empty() {
            builder = builder.references(MessageId::from(self.references.clone()));
        }
        for att in &self.inline_attachments {
            let mime = if att.mime.trim().is_empty() {
                "application/octet-stream"
            } else {
                att.mime.as_str()
            };
            builder = builder.attachment(mime, att.name.clone(), att.bytes.clone());
        }
        for path in &self.attachments {
            let data = std::fs::read(path).map_err(|error| {
                ComposeError::Attachment(path.display().to_string(), error.to_string())
            })?;
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            builder = builder.attachment("application/octet-stream", name, data);
        }
        Ok(builder
            .write_to_vec()
            .expect("writing to a Vec does not fail"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::parse;

    fn original() -> Message {
        parse(
            b"From: Ann <ann@example.com>\r\nTo: me@example.com, Bob <bob@example.com>\r\n\
              Cc: Ann <ann@example.com>, carol@example.com\r\nSubject: Lunch\r\n\
              Date: Thu, 03 Dec 2026 10:00:00 +0000\r\nMessage-ID: <m1@example.com>\r\n\r\n\
              Noon?\r\n> earlier\r\n",
        )
    }

    #[test]
    fn addresses_are_read_as_typed() {
        let list = parse_addresses(r#"a@b.co; "Doe, Jane" <jane@d.example>,  "#).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].name, "Doe, Jane");
        assert_eq!(list[1].address, "jane@d.example");
        assert_eq!(
            parse_addresses("bob"),
            Err(ComposeError::BadAddress("bob".into()))
        );
        assert_eq!(
            Draft::default().recipients(),
            Err(ComposeError::NoRecipient)
        );
    }

    #[test]
    fn replies_quote_and_thread_and_reply_all_skips_me() {
        let o = original();
        let r = Draft::reply(&o, "ME@example.com", false);
        assert_eq!(r.to, "Ann <ann@example.com>");
        assert_eq!(r.cc, "");
        assert_eq!(r.subject, "Re: Lunch");
        assert!(r
            .body
            .contains("Ann <ann@example.com> wrote:\n> Noon?\n>> earlier"));
        assert_eq!(r.in_reply_to.as_deref(), Some("m1@example.com"));
        assert_eq!(r.references, ["m1@example.com"]);
        let all = Draft::reply(&o, "me@example.com", true);
        assert_eq!(all.cc, "Bob <bob@example.com>, carol@example.com");
        assert_eq!(
            Draft::reply(&parse(b"Subject: RE: x\r\n\r\n"), "", false).subject,
            "RE: x"
        );
        let f = Draft::forward(&o);
        assert_eq!(f.subject, "Fwd: Lunch");
        assert!(
            f.to.is_empty() && f.body.contains("Forwarded message") && f.body.contains("Noon?")
        );
    }

    #[test]
    fn a_draft_builds_each_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("one.txt");
        let two = dir.path().join("two.bin");
        std::fs::write(&one, "one").unwrap();
        std::fs::write(&two, [0, 1, 2]).unwrap();
        let draft = Draft {
            to: "a@example.com".into(),
            attachments: vec![one, two],
            ..Draft::default()
        };
        let raw = draft.build("", "me@example.com").unwrap();
        let message = parse(&raw);
        assert_eq!(
            message
                .attachments
                .iter()
                .map(|attachment| attachment.name.as_str())
                .collect::<Vec<_>>(),
            ["one.txt", "two.bin"]
        );
    }

    #[test]
    fn a_draft_is_built_into_a_message_without_its_bcc() {
        let mut d = Draft::reply(&original(), "me@example.com", true);
        d.bcc = "secret@example.com".into();
        d.body = "Yes.\n".into();
        let raw = d.build("Me", "me@example.com").unwrap();
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(!text.contains("secret@example.com"));
        assert!(text.contains("In-Reply-To: <m1@example.com>"), "{text}");
        let back = parse(&raw);
        assert_eq!(back.from[0].shown(), "Me <me@example.com>");
        assert_eq!(back.to[0].address, "ann@example.com");
        assert_eq!(back.subject, "Re: Lunch");
        assert_eq!(back.text.trim(), "Yes.");
        assert!(back.message_id.is_some());
        assert_eq!(
            d.recipients().unwrap(),
            [
                "ann@example.com",
                "bob@example.com",
                "carol@example.com",
                "secret@example.com"
            ]
        );
    }

    #[test]
    fn incomplete_drafts_still_build_valid_rfc5322_bytes() {
        let empty = Draft::default();
        let raw = empty.build_draft("Me", "me@example.com").unwrap();
        let parsed = parse(&raw);
        assert_eq!(parsed.from[0].address, "me@example.com");
        assert!(parsed.to.is_empty());
        assert!(parsed.subject.is_empty());

        let partial = Draft {
            to: "still-typing".into(),
            bcc: "hidden@example.com".into(),
            subject: "".into(),
            body: "Work in progress".into(),
            ..Draft::default()
        };
        let raw = partial.build_draft("", "me@example.com").unwrap();
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.contains("Bcc: <hidden@example.com>"), "{text}");
        assert!(text.contains("To: still-typing"), "{text}");
        let parsed = parse(&raw);
        assert_eq!(parsed.text.trim(), "Work in progress");
        assert_eq!(parsed.bcc.len(), 1);
        assert_eq!(parsed.bcc[0].address, "hidden@example.com");
    }

    #[test]
    fn draft_roundtrip_preserves_bcc_and_inline_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let disk_file = dir.path().join("extra.txt");
        std::fs::write(&disk_file, b"extra bytes").unwrap();

        let original_draft = Draft {
            to: "alice@example.com".into(),
            cc: "bob@example.com".into(),
            bcc: "Secret <secret@example.com>, audit@example.com".into(),
            subject: "Quarterly Plan".into(),
            body: "Draft body text".into(),
            inline_attachments: vec![AttachmentData {
                name: "report.pdf".into(),
                mime: "application/pdf".into(),
                bytes: b"%PDF-1.7\n".to_vec(),
            }],
            attachments: vec![disk_file],
            in_reply_to: Some("m0@example.com".into()),
            references: vec!["m0@example.com".into()],
        };

        let raw_draft = original_draft.build_draft("Me", "me@example.com").unwrap();
        let parsed = parse(&raw_draft);
        assert_eq!(parsed.bcc.len(), 2);
        assert_eq!(parsed.bcc[0].shown(), "Secret <secret@example.com>");
        assert_eq!(parsed.bcc[1].address, "audit@example.com");
        assert_eq!(parsed.attachments.len(), 2);
        assert_eq!(parsed.attachments[0].name, "report.pdf");
        assert_eq!(parsed.attachments[0].mime, "application/pdf");
        assert_eq!(parsed.attachments[1].name, "extra.txt");
        assert_eq!(
            crate::message::attachment(&raw_draft, 0).unwrap(),
            b"%PDF-1.7\n"
        );
        assert_eq!(
            crate::message::attachment(&raw_draft, 1).unwrap(),
            b"extra bytes"
        );

        // Reconstruct an edited Draft from the parsed draft and verify resaving + sending.
        let preserved: Vec<AttachmentData> = parsed
            .attachments
            .iter()
            .enumerate()
            .filter_map(|(i, att)| {
                Some(AttachmentData {
                    name: att.name.clone(),
                    mime: att.mime.clone(),
                    bytes: crate::message::attachment(&raw_draft, i)?,
                })
            })
            .collect();
        let edited = Draft {
            to: parsed
                .to
                .iter()
                .map(Mailbox::shown)
                .collect::<Vec<_>>()
                .join(", "),
            cc: parsed
                .cc
                .iter()
                .map(Mailbox::shown)
                .collect::<Vec<_>>()
                .join(", "),
            bcc: parsed
                .bcc
                .iter()
                .map(Mailbox::shown)
                .collect::<Vec<_>>()
                .join(", "),
            subject: parsed.subject.clone(),
            body: format!("{} (edited)", parsed.text.trim()),
            attachments: Vec::new(),
            inline_attachments: preserved,
            in_reply_to: parsed.in_reply_to.clone(),
            references: parsed.references.clone(),
        };

        // Re-saved draft keeps Bcc and both attachments.
        let resaved = edited.build_draft("Me", "me@example.com").unwrap();
        let parsed2 = parse(&resaved);
        assert_eq!(parsed2.bcc.len(), 2);
        assert_eq!(parsed2.attachments.len(), 2);
        assert_eq!(
            crate::message::attachment(&resaved, 0).unwrap(),
            b"%PDF-1.7\n"
        );
        assert_eq!(
            crate::message::attachment(&resaved, 1).unwrap(),
            b"extra bytes"
        );

        // Sending strips Bcc from headers but keeps Bcc in envelope recipients and keeps attachments!
        let sent_recipients = edited.recipients().unwrap();
        assert!(sent_recipients.contains(&"secret@example.com".to_string()));
        assert!(sent_recipients.contains(&"audit@example.com".to_string()));
        let sent_raw = edited.build("Me", "me@example.com").unwrap();
        let parsed_sent = parse(&sent_raw);
        assert!(parsed_sent.bcc.is_empty());
        assert_eq!(parsed_sent.attachments.len(), 2);
        assert_eq!(
            crate::message::attachment(&sent_raw, 0).unwrap(),
            b"%PDF-1.7\n"
        );
    }
}
