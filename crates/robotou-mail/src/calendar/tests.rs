use super::{parse, Scope};
fn sample(time: &str) -> String {
    format!("From: Alice <host@example.org>\r\nContent-Type: multipart/alternative; boundary=example\r\n\r\n--example\r\nContent-Type: text/plain\r\n\r\nAgenda\r\n--example\r\nContent-Type: text/calendar; charset=utf-8; method=\"REQUEST\"\r\nContent-Disposition: inline\r\n\r\nBEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nORGANIZER;CN=\"A: B; C\":mailto:host@example.org\r\nUID:test@example.org\r\nDTSTAMP:20261001T010203Z\r\n{time}\r\nATTENDEE;CN=\"王, 小强\":mailto:me@example.org\r\nSUMMARY:邀请\\, 第一\r\n 场\\; test\r\nLOCATION:Hall\\n2\r\nATTACH:https://example.test/file\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n--example--\r\n")
}
fn read(s: &str) -> super::Event {
    parse::read(s.as_bytes()).unwrap().1.unwrap()
}
#[test]
fn inline_quoted_unicode_all_day_and_series() {
    let msg = sample(
        "DTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261225\r\nRRULE:FREQ=WEEKLY;BYDAY=TH",
    );
    let e = read(&msg);
    assert!(e.all_day && e.replyable);
    assert_eq!(e.end, "2026-12-25");
    assert_eq!(e.title, "邀请, 第一场; test");
    assert_eq!(e.location, "Hall 2");
    assert_eq!(e.attendees[0].name, "王, 小强");
    assert_eq!(e.scope, Scope::Series);
    assert!(!e.calendar.join("").contains("TRIGGER"));
    let mut broken = msg.as_bytes().to_vec();
    let i = msg.find("邀请").unwrap() + 1;
    broken.splice(i..i, b"\r\n ".iter().copied());
    assert_eq!(parse::read(&broken).unwrap().1.unwrap().title, e.title);
}
#[test]
fn malformed_ambiguous_and_over_limit_are_never_actionable() {
    let original = sample("DTSTART:20261224T080000Z");
    for s in [
        original.replace("method=\"REQUEST\"", "method=REPLY"),
        original.replace("Alice <host", "Alice <other"),
        original.replace("METHOD:REQUEST", "METHOD:REPLY"),
        original.replace("mailto:host", "mailto:host?cc=bad"),
        original.replace("UID:", "UID:extra\r\nUID:"),
        original.replace("SUMMARY:", &format!("SUMMARY:{}", "x".repeat(8193))),
        original.replace("SUMMARY:", &format!("SUMMARY:{}", "x".repeat(262145))),
        original.replace("END:VCALENDAR", "END:VEVENT"),
        original.replace("DTSTART:", "RRULE:FREQ=MONTHLY;BYSETPOS=2\r\nDTSTART:"),
        original.replace(
            "DTSTART:20261224T080000Z",
            "DTSTART;TZID=My/Unknown:20261224T080000",
        ),
    ] {
        assert!(parse::read(s.as_bytes())
            .unwrap()
            .1
            .is_none_or(|e| !e.replyable));
    }
    let c = read(&original.replace("REQUEST", "CANCEL"));
    assert!(c.canceled && !c.replyable);
}
#[test]
fn named_numeric_and_daylight_transitions_do_not_guess() {
    let numeric = read(&sample("DTSTART:20261001T133000+0530"));
    assert_eq!(numeric.calendar, ["DTSTART:20261001T080000Z"]);
    let ny = |t: &str| sample(&format!("DTSTART;TZID=America/New_York:{t}"));
    assert_eq!(
        read(&ny("20260701T090000")).calendar,
        ["DTSTART:20260701T130000Z"]
    );
    assert_eq!(
        read(&ny("20260101T090000")).calendar,
        ["DTSTART:20260101T140000Z"]
    );
    let zone="BEGIN:VTIMEZONE\r\nTZID:America/New_York\r\nBEGIN:DAYLIGHT\r\nDTSTART:20070311T020000\r\nTZOFFSETFROM:-0500\r\nTZOFFSETTO:-0400\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=2SU\r\nEND:DAYLIGHT\r\nBEGIN:STANDARD\r\nDTSTART:20071104T020000\r\nTZOFFSETFROM:-0400\r\nTZOFFSETTO:-0500\r\nRRULE:FREQ=YEARLY;BYMONTH=11;BYDAY=1SU\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n";
    let zoned = |t: &str| ny(t).replace("BEGIN:VEVENT", &format!("{zone}BEGIN:VEVENT"));
    for t in ["20260308T023000", "20261101T013000"] {
        assert!(!read(&ny(t)).replyable);
        assert!(!read(&zoned(t)).replyable);
    }
    let e = read(&zoned("20261101T023000"));
    assert!(e.replyable && e.calendar.contains(&"END:VTIMEZONE".to_string()));
    assert_eq!(e.start, "2026-11-01 02:30:00 America/New_York");
}
#[test]
fn attached_calendar_in_forwarded_message_is_inert_and_duplicate_senders_cannot_match() {
    let s = sample("DTSTART:20261224T080000Z");
    let nested = format!("From: host@example.org\r\nContent-Type: message/rfc822\r\n\r\n{s}");
    assert!(parse::read(nested.as_bytes()).is_none());
    assert!(!read(&format!("From: host@example.org\r\n{s}")).replyable);
    let attachment = s.replace(
        "Content-Disposition: inline",
        "Content-Disposition: attachment; filename=\"event.ics\"",
    );
    assert!(read(&attachment).replyable);
    assert!(!read(&attachment.replace("text/calendar", "application/octet-stream")).replyable);
}
