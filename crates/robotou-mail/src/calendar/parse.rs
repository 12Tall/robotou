use super::{model::*, time};
use mail_parser::MessageParser;
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub(super) struct Line {
    pub name: String,
    pub params: Vec<(String, String)>,
    pub value: String,
}
impl Line {
    pub fn param(&self, key: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    fn parse(raw: &str) -> Option<Self> {
        let mut quote = false;
        let mut pos = 0;
        let mut pieces = vec![];
        for (i, c) in raw.char_indices() {
            match c {
                '"' => quote = !quote,
                ';' | ':' if !quote => {
                    pieces.push(&raw[pos..i]);
                    pos = i + 1;
                    if c == ':' {
                        break;
                    }
                    if pieces.len() > 24 {
                        return None;
                    }
                }
                _ => (),
            }
        }
        if !raw[..pos].ends_with(':') {
            return None;
        }
        let token =
            |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !token(pieces.first()?) {
            return None;
        }
        let mut params = vec![];
        for p in &pieces[1..] {
            let (k, v) = p.split_once('=')?;
            let k = k.to_ascii_uppercase();
            if !token(&k) || params.iter().any(|(name, _)| name == &k) {
                return None;
            }
            let v = if let Some(t) = v.strip_prefix('"') {
                t.strip_suffix('"')?
            } else {
                v
            };
            if v.is_empty() || v.contains('"') {
                return None;
            }
            params.push((k, v.to_owned()));
        }
        Some(Self {
            name: pieces[0].to_ascii_uppercase(),
            params,
            value: raw[pos..].to_owned(),
        })
    }
}

pub(super) fn single<'a>(lines: &'a [Line], name: &str) -> Option<&'a Line> {
    let mut i = lines.iter().filter(|l| l.name == name);
    let l = i.next()?;
    i.next().is_none().then_some(l)
}
fn text(s: &str) -> Option<String> {
    let mut result = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        result.push(if c == '\\' {
            match chars.next()? {
                'n' | 'N' => ' ',
                x @ (';' | ',' | '\\') => x,
                _ => return None,
            }
        } else {
            c
        });
    }
    Some(result)
}
pub(super) fn address(s: &str) -> bool {
    let Some((u, d)) = s.split_once('@') else {
        return false;
    };
    s.len() <= 254
        && !u.is_empty()
        && u.len() <= 64
        && !u.starts_with('.')
        && !u.ends_with('.')
        && !u.contains("..")
        && u.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-=".contains(&b))
        && d.contains('.')
        && d.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}
fn mailto(l: &Line) -> Option<String> {
    let (scheme, s) = l.value.split_once(':')?;
    (scheme.eq_ignore_ascii_case("mailto") && address(s)).then(|| s.to_owned())
}
fn unfold(bytes: &[u8]) -> Option<Vec<Line>> {
    if bytes.len() > 262144 {
        return None;
    }
    let mut lines: Vec<Vec<u8>> = vec![];
    for raw in bytes.split(|b| *b == 10) {
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        if raw.is_empty() {
            continue;
        }
        if raw.len() > 8192 || lines.len() >= 2048 {
            return None;
        }
        if matches!(raw[0], 9 | 32) {
            let last = lines.last_mut()?;
            if last.len() + raw.len() > 8193 {
                return None;
            }
            last.extend_from_slice(&raw[1..]);
        } else {
            lines.push(raw.to_vec())
        }
    }
    lines
        .into_iter()
        .map(|v| {
            let s = std::str::from_utf8(&v).ok()?;
            if s.chars().any(|c| {
                c.is_control() || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            }) {
                return None;
            }
            Line::parse(s)
        })
        .collect()
}
fn event(bytes: &[u8], mime: &str, from: &str) -> Option<Event> {
    let (mut stack, mut root, mut fields, mut zone) = (vec![], vec![], vec![], vec![]);
    let (mut started, mut found, mut extra) = (false, false, false);
    for l in unfold(bytes)? {
        if l.name == "BEGIN" {
            let kind = l.value.to_ascii_uppercase();
            match (stack.len(), kind.as_str()) {
                (0, "VCALENDAR") if !started => started = true,
                (1, "VEVENT") if !found => found = true,
                (1, "VTIMEZONE") if zone.is_empty() => zone.push(l.clone()),
                (2, "STANDARD" | "DAYLIGHT") if stack[1] == "VTIMEZONE" => zone.push(l.clone()),
                (2, "VALARM") if stack[1] == "VEVENT" => (),
                (0, _) => return None,
                _ => extra = true,
            }
            if stack.len() >= 6 {
                return None;
            }
            stack.push(kind);
        } else if l.name == "END" {
            if !stack.pop()?.eq_ignore_ascii_case(&l.value) {
                return None;
            }
            if stack.get(1).is_some_and(|s| s == "VTIMEZONE")
                || l.value.eq_ignore_ascii_case("VTIMEZONE")
            {
                zone.push(l)
            }
        } else {
            match stack.len() {
                0 => return None,
                1 => root.push(l),
                2 if stack[1] == "VEVENT" => fields.push(l),
                _ if stack[1] == "VTIMEZONE" => zone.push(l),
                _ => (),
            }
        }
    }
    if !found || !stack.is_empty() {
        return None;
    }
    for key in [
        "UID",
        "DTSTAMP",
        "DTSTART",
        "DTEND",
        "DURATION",
        "SEQUENCE",
        "RECURRENCE-ID",
        "SUMMARY",
        "LOCATION",
        "STATUS",
        "ORGANIZER",
        "RRULE",
    ] {
        if fields.iter().filter(|l| l.name == key).count() > 1 {
            return None;
        }
    }
    let field = |name: &str| single(&fields, name);
    let val = |name: &str| field(name).map_or("", |l| l.value.as_str());
    let method = single(&root, "METHOD").map_or(String::new(), |l| l.value.to_ascii_uppercase());
    let organizer = mailto(field("ORGANIZER")?)?;
    let mut attendees = vec![];
    for l in fields.iter().filter(|l| l.name == "ATTENDEE") {
        let email = mailto(l)?;
        if attendees.len() >= 100
            || attendees
                .iter()
                .any(|a: &Person| a.email.eq_ignore_ascii_case(&email))
        {
            return None;
        }
        attendees.push(Person {
            email,
            name: l.param("CN").unwrap_or("").to_owned(),
            partstat: l.param("PARTSTAT").unwrap_or("").to_ascii_uppercase(),
        })
    }
    let uid = val("UID").to_string();
    let stamp = val("DTSTAMP").to_owned();
    let seq = val("SEQUENCE");
    let sequence = if field("SEQUENCE").is_none() {
        0
    } else {
        seq.parse::<u32>().ok()?
    };
    if uid.is_empty()
        || uid.len() > 512
        || sequence > i32::MAX as u32
        || !seq.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    // A recognized update invalidates an older preview even if its new
    // timezone or recurrence cannot be represented in our outbound subset.
    let valid = !extra
        && method.eq_ignore_ascii_case(mime)
        && matches!(method.as_str(), "REQUEST" | "CANCEL")
        && organizer.eq_ignore_ascii_case(from)
        && single(&root, "VERSION")?.value == "2.0"
        && time::utc(&stamp).is_some();
    let canceled = method == "CANCEL" || val("STATUS").eq_ignore_ascii_case("CANCELLED");
    let rule = val("RRULE").to_owned();
    let recurrence = fields
        .iter()
        .filter(|l| matches!(l.name.as_str(), "RRULE" | "RDATE" | "EXDATE"))
        .map(|l| format!("{}={}", l.name, l.value))
        .collect::<Vec<_>>()
        .join(" · ");
    let instance = field("RECURRENCE-ID");
    let scope = if instance.is_some() {
        Scope::Instance
    } else if !recurrence.is_empty() {
        Scope::Series
    } else {
        Scope::Event
    };
    let mut calendar = vec![];
    let times = time::resolve(&fields, &zone, &mut calendar);
    let start = field("DTSTART");
    let supported = times.is_some()
        && field("DURATION").is_none()
        && instance.is_none_or(|l| l.param("RANGE").is_none() && recurrence.is_empty())
        && field("RRULE").is_none_or(|_| time::simple_rule(&rule))
        && !fields
            .iter()
            .any(|l| matches!(l.name.as_str(), "EXDATE" | "RDATE"));
    let display = |l: Option<&Line>| l.map(time::display).unwrap_or_default();
    let recurrence_id = display(instance);
    let all_day = start.is_some_and(|l| l.value.len() == 8);
    let replyable = valid
        && supported
        && !canceled
        && start.is_some()
        && !attendees.is_empty()
        && !val("SUMMARY").trim().is_empty()
        && val("SUMMARY").len() <= 1024
        && attendees
            .iter()
            .all(|a| !a.email.eq_ignore_ascii_case(&organizer));
    Some(Event {
        uid,
        stamp,
        sequence,
        organizer,
        attendees,
        method,
        canceled,
        scope,
        recurrence_id,
        recurrence,
        all_day,
        start: display(start),
        end: display(field("DTEND")),
        title: text(val("SUMMARY"))?,
        location: text(val("LOCATION"))?,
        valid,
        replyable,
        calendar,
    })
}

pub(super) fn read(raw: &[u8]) -> Option<(String, Option<Event>)> {
    let m = MessageParser::default().parse(raw)?;
    let mut parts = m.root().parts().filter(|p| {
        p.is_content_type("text", "calendar")
            || p.attachment_name()
                .is_some_and(|s| s.to_ascii_lowercase().ends_with(".ics"))
    });
    let p = parts.next()?;
    if parts.next().is_some() || p.decoded_len() > 262144 {
        return Some((String::new(), None));
    }
    let (bytes, errors) = p.decoded_checked();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let mut from = m.all_from().flat_map(|list| list.mailboxes());
    let sender = from.next().and_then(|a| a.address()).unwrap_or_default();
    let method = p
        .content_type()
        .filter(|ct| {
            p.is_content_type("text", "calendar")
                && errors.is_empty()
                && p.headers().all("Content-Type").count() == 1
                && m.root_part().headers().all("From").count() == 1
                && from.next().is_none()
                && ct.attributes().filter(|(k, _)| *k == "method").count() == 1
                && ct.attribute("charset").is_none_or(|c| {
                    c.eq_ignore_ascii_case("utf-8") || c.eq_ignore_ascii_case("us-ascii")
                })
        })
        .and_then(|c| c.attribute("method"))
        .unwrap_or("");
    Some((digest, event(&bytes, method, sender)))
}
