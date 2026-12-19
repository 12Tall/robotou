use super::{model::*, parse::address};
use crate::{offline::Local, AttachmentData, Draft};

pub struct Response {
    card: Invitation,
    selection: Selection,
    pub(crate) draft: Draft,
}
impl Response {
    pub fn sender(&self) -> &str {
        &self.selection.sender
    }
    pub(crate) fn reserve(&self, local: &Local, id: &str) -> Option<()> {
        self.card.reserve(local, &self.selection, id)
    }
}

fn fold(out: &mut String, line: &str) {
    let mut used = 0;
    for c in line.chars() {
        if used + c.len_utf8() > 75 {
            out.push_str("\r\n ");
            used = 1
        }
        used += c.len_utf8();
        out.push(c)
    }
    out.push_str("\r\n");
}
impl Invitation {
    pub fn response(self, s: Selection) -> Option<Response> {
        let e = self.event.as_ref()?;
        if self.state != State::Available
            || !e.replyable
            || s.scope != e.scope
            || s.digest != self.digest
            || s.previous.as_ref() != self.previous.as_ref().map(|h| &h.id)
            || !address(&s.sender)
            || !e.attendees.iter().any(|a| a.email == s.attendee)
            || s.sender.eq_ignore_ascii_case(&e.organizer)
            || s.alias == s.sender.eq_ignore_ascii_case(&s.attendee)
        {
            return None;
        }
        let mut out = String::new();
        for line in [
            "BEGIN:VCALENDAR",
            "PRODID:-//robotou//Mail//EN",
            "VERSION:2.0",
            "METHOD:REPLY",
        ] {
            fold(&mut out, line)
        }
        let mut lines = e.calendar.iter().peekable();
        if lines
            .peek()
            .is_some_and(|l| l.eq_ignore_ascii_case("BEGIN:VTIMEZONE"))
        {
            for l in lines.by_ref() {
                fold(&mut out, l);
                if l.eq_ignore_ascii_case("END:VTIMEZONE") {
                    break;
                }
            }
        }
        fold(&mut out, "BEGIN:VEVENT");
        fold(&mut out, &format!("UID:{}", e.uid));
        fold(
            &mut out,
            &format!("DTSTAMP:{}", chrono::Utc::now().format("%Y%m%dT%H%M%SZ")),
        );
        fold(&mut out, &format!("SEQUENCE:{}", e.sequence));
        for l in lines {
            fold(&mut out, l)
        }
        fold(&mut out, &format!("ORGANIZER:mailto:{}", e.organizer));
        let alias = if s.alias {
            format!(";SENT-BY=\"mailto:{}\"", s.sender)
        } else {
            String::new()
        };
        let partstat = s.choice.partstat();
        fold(
            &mut out,
            &format!("ATTENDEE;PARTSTAT={partstat}{alias}:mailto:{}", s.attendee),
        );
        let title = e
            .title
            .replace('\\', "\\\\")
            .replace(';', "\\;")
            .replace(',', "\\,");
        fold(&mut out, &format!("SUMMARY:{title}"));
        fold(&mut out, "END:VEVENT");
        fold(&mut out, "END:VCALENDAR");
        let draft = Draft {
            to: e.organizer.clone(),
            subject: format!("{partstat} · {}", e.title),
            body: format!("{} · {partstat}\n{}", s.attendee, e.title),
            inline_attachments: vec![AttachmentData {
                name: "reply.ics".into(),
                mime: "text/calendar; method=REPLY; charset=UTF-8".into(),
                bytes: out.into_bytes(),
            }],
            ..Draft::default()
        };
        Some(Response {
            card: self,
            selection: s,
            draft,
        })
    }
}
