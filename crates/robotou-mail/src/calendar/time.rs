//! Preserve wall times with a bounded zone definition. Never guess a zone
//! or silently choose one side of a daylight-saving gap or overlap.
use super::parse::{single, Line};
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone};

fn datetime(s: &str) -> Option<NaiveDateTime> {
    if s.len() != 15 || !s.is_ascii() {
        return None;
    }
    NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%S")
        .ok()
        .filter(|d| d.format("%Y%m%dT%H%M%S").to_string() == s)
}
pub(super) fn utc(s: &str) -> Option<NaiveDateTime> {
    datetime(s.strip_suffix('Z')?)
}
fn offset(s: &str) -> Option<i64> {
    if s.len() != 5
        || !matches!(s.as_bytes()[0], b'+' | b'-')
        || !s.as_bytes()[1..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let h = s[1..3].parse::<i64>().ok()?;
    let m = s[3..].parse::<i64>().ok()?;
    (h < 24 && m < 60 && s != "-0000")
        .then_some((h * 60 + m) * if s.starts_with('-') { -1 } else { 1 })
}
pub(super) fn display(l: &Line) -> String {
    let v = &l.value;
    let time = if let Some(t) = utc(v) {
        format!("{} UTC", t.format("%Y-%m-%d %H:%M:%S"))
    } else if let Some(t) = datetime(v) {
        t.format("%Y-%m-%d %H:%M:%S").to_string()
    } else if v.len() == 8 {
        NaiveDate::parse_from_str(v, "%Y%m%d")
            .map(|d| d.to_string())
            .unwrap_or_else(|_| v.clone())
    } else {
        v.clone()
    };
    l.param("TZID")
        .map_or(time.clone(), |z| format!("{time} {z}"))
}
fn rule(s: &str) -> Option<std::collections::BTreeMap<&str, &str>> {
    let mut out = std::collections::BTreeMap::new();
    for p in s.split(';') {
        let (k, v) = p.split_once('=')?;
        if v.is_empty() || out.insert(k, v).is_some() {
            return None;
        }
    }
    Some(out)
}
fn weekday(s: &str) -> Option<u32> {
    ["MO", "TU", "WE", "TH", "FR", "SA", "SU"]
        .iter()
        .position(|x| *x == s)
        .map(|i| i as u32)
}
pub(super) fn simple_rule(s: &str) -> bool {
    let Some(parts) = rule(s) else { return false };
    parts.contains_key("FREQ")
        && !(parts.contains_key("COUNT") && parts.contains_key("UNTIL"))
        && parts.iter().all(|(&k, &v)| match k {
            "FREQ" => matches!(v, "DAILY" | "WEEKLY" | "MONTHLY" | "YEARLY"),
            "INTERVAL" | "COUNT" => v
                .parse::<u32>()
                .is_ok_and(|n| n > 0 && n <= i32::MAX as u32),
            "UNTIL" => {
                utc(v).is_some() || (v.len() == 8 && NaiveDate::parse_from_str(v, "%Y%m%d").is_ok())
            }
            "BYDAY" => v.split(',').all(|d| weekday(d).is_some()),
            "WKST" => weekday(v).is_some(),
            _ => false,
        })
}

// One fixed STANDARD or two complementary annual observances, each
// specified by the nth weekday of a month. No transition expansion.
struct Change {
    start: NaiveDateTime,
    from: i64,
    to: i64,
    annual: Option<(u32, i32, u32)>,
}
impl Change {
    fn at(&self, year: i32) -> Option<NaiveDateTime> {
        let (month, n, day) = self.annual?;
        let mut dates = (1..=31)
            .filter_map(|d| NaiveDate::from_ymd_opt(year, month, d))
            .filter(|d| d.weekday().num_days_from_monday() == day);
        let date = if n < 0 {
            dates.rev().nth((-n - 1) as usize)?
        } else {
            dates.nth((n - 1) as usize)?
        };
        Some(date.and_time(self.start.time()))
    }
}
fn zone_data(zone: &[Line], name: &str, output: &mut Vec<String>) -> Option<Vec<Change>> {
    if single(zone, "TZID")?.value != name {
        return None;
    }
    let mut changes = vec![];
    let mut daylight = 0;
    let mut pos = 0;
    while pos < zone.len() {
        let line = &zone[pos];
        pos += 1;
        if !line.params.is_empty() {
            return None;
        }
        match line.name.as_str() {
            "BEGIN" | "END" | "TZID" | "DTSTART" | "TZOFFSETFROM" | "TZOFFSETTO" | "RRULE" => {
                output.push(format!("{}:{}", line.name, line.value))
            }
            "TZNAME" | "TZURL" | "LAST-MODIFIED" => continue,
            k if k.starts_with("X-") => continue,
            _ => return None,
        }
        if line.name != "BEGIN" || line.value.eq_ignore_ascii_case("VTIMEZONE") {
            continue;
        }
        if line.value.eq_ignore_ascii_case("DAYLIGHT") {
            daylight += 1
        }
        let fields = &zone[pos..];
        let f = &fields[..fields.iter().position(|l| l.name == "END")?];
        let start = datetime(&single(f, "DTSTART")?.value)?;
        let from = offset(&single(f, "TZOFFSETFROM")?.value)?;
        let to = offset(&single(f, "TZOFFSETTO")?.value)?;
        let annual = if f.iter().any(|l| l.name == "RRULE") {
            let r = rule(&single(f, "RRULE")?.value)?;
            if r.len() != 3 || r.get("FREQ") != Some(&"YEARLY") {
                return None;
            }
            let month = r.get("BYMONTH")?.parse().ok()?;
            let v = r.get("BYDAY")?;
            let day = weekday(v.get(v.len().checked_sub(2)?..)?)?;
            let n = v[..v.len() - 2].parse::<i32>().ok()?;
            if !matches!(n,-4..=-1|1..=4) {
                return None;
            }
            Some((month, n, day))
        } else {
            None
        };
        let c = Change {
            start,
            from,
            to,
            annual,
        };
        if annual.is_some() && c.at(start.year())? != start {
            return None;
        }
        changes.push(c);
    }
    match &changes[..] {
        [a] if daylight == 0 && a.from == a.to && a.annual.is_none() => Some(changes),
        [a, b]
            if daylight == 1
                && a.from == b.to
                && a.to == b.from
                && a.annual.is_some()
                && b.annual.is_some() =>
        {
            Some(changes)
        }
        _ => None,
    }
}
fn wall(d: NaiveDateTime, changes: &[Change]) -> Option<NaiveDateTime> {
    let mut minutes = changes.first()?.to;
    if changes.len() == 2 {
        let mut stamps = vec![];
        for c in changes {
            let at = c.at(d.year())?;
            if at < c.start {
                return None;
            }
            let after = at.checked_add_signed(Duration::minutes(c.to - c.from))?;
            if d >= at.min(after) && d < at.max(after) {
                return None;
            }
            stamps.push((at, c));
        }
        stamps.sort_by_key(|(at, _)| *at);
        if stamps[0].0 == stamps[1].0 {
            return None;
        }
        minutes = stamps[0].1.from;
        for (at, c) in stamps {
            if d >= at {
                minutes = c.to
            }
        }
    }
    d.checked_sub_signed(Duration::minutes(minutes))
}
pub(super) fn resolve(fields: &[Line], zone: &[Line], out: &mut Vec<String>) -> Option<()> {
    let get = |n: &str| single(fields, n);
    let mut start = None;
    let mut kind = None;
    let mut def = None;
    for key in ["DTSTART", "DTEND", "RECURRENCE-ID"] {
        let Some(l) = get(key) else { continue };
        let tz = l.param("TZID");
        let v = &l.value;
        if !v.is_ascii()
            || l.params
                .iter()
                .any(|(n, _)| !matches!(n.as_str(), "TZID" | "VALUE"))
        {
            return None;
        }
        let date = l
            .param("VALUE")
            .is_some_and(|s| s.eq_ignore_ascii_case("DATE"));
        if !date
            && l.param("VALUE")
                .is_some_and(|s| !s.eq_ignore_ascii_case("DATE-TIME"))
        {
            return None;
        }
        if kind.replace((date, tz)).is_some_and(|k| k != (date, tz)) {
            return None;
        }
        let (stamp, line) = if let Some(name) = tz {
            if date
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-/ .".contains(&b))
            {
                return None;
            }
            let d = datetime(v)?;
            if zone.is_empty() {
                if get("RRULE").is_some() || get("RECURRENCE-ID").is_some() {
                    return None;
                }
                let d = name
                    .parse::<chrono_tz::Tz>()
                    .ok()?
                    .from_local_datetime(&d)
                    .single()?
                    .naive_utc();
                (d, format!("{key}:{}", d.format("%Y%m%dT%H%M%SZ")))
            } else {
                if def.is_none() {
                    def = Some(zone_data(zone, name, out)?)
                }
                (wall(d, def.as_ref()?)?, format!("{key};TZID={name}:{v}"))
            }
        } else if date && v.len() == 8 {
            (
                NaiveDate::parse_from_str(v, "%Y%m%d")
                    .ok()?
                    .and_hms_opt(0, 0, 0)?,
                format!("{key};VALUE=DATE:{v}"),
            )
        } else if !date {
            let d = if v.len() == 20 {
                datetime(&v[..15])?.checked_sub_signed(Duration::minutes(offset(&v[15..])?))?
            } else {
                utc(v)?
            };
            (d, format!("{key}:{}", d.format("%Y%m%dT%H%M%SZ")))
        } else {
            return None;
        };
        if key == "DTSTART" {
            start = Some(stamp)
        }
        if key == "DTEND" && stamp <= start? {
            return None;
        }
        out.push(line);
    }
    Some(())
}
