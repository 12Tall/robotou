//! The local calendar stores a fixed offset, not a time-zone rule. Never use
//! the machine's current offset to interpret an Outlook wall clock. Windows
//! names containing "Standard Time" are NOT necessarily fixed (e.g. Pacific).
use super::*;

// Windows name, aliases, minutes east of UTC, first full supported year.
// Only include periods without offset changes. Earlier events and regions
// with DST must not be approximated using today's offset.
const FIXED: &[(&str, &[&str], i32, i32)] = &[
    ("UTC", &["Z", "GMT", "Etc/UTC", "Etc/GMT"], 0, 1),
    (
        "China Standard Time",
        &["Asia/Shanghai", "Asia/Hong_Kong", "Asia/Macau", "PRC"],
        480,
        1992,
    ),
    ("Taipei Standard Time", &["Asia/Taipei"], 480, 1980),
    (
        "Singapore Standard Time",
        &["Asia/Singapore", "Asia/Kuala_Lumpur"],
        480,
        1982,
    ),
    ("Tokyo Standard Time", &["Asia/Tokyo", "Japan"], 540, 1952),
    ("Korea Standard Time", &["Asia/Seoul"], 540, 1989),
    (
        "India Standard Time",
        &["Asia/Kolkata", "Asia/Calcutta"],
        330,
        1946,
    ),
    (
        "Nepal Standard Time",
        &["Asia/Kathmandu", "Asia/Katmandu"],
        345,
        1987,
    ),
    (
        "SE Asia Standard Time",
        &["Asia/Bangkok", "Asia/Ho_Chi_Minh", "Asia/Jakarta"],
        420,
        1976,
    ),
    (
        "Arabian Standard Time",
        &["Asia/Dubai", "Asia/Muscat"],
        240,
        1971,
    ),
    ("Arab Standard Time", &["Asia/Riyadh"], 180, 1970),
    ("Russian Standard Time", &["Europe/Moscow"], 180, 2015),
    ("E. Africa Standard Time", &["Africa/Nairobi"], 180, 1970),
    (
        "South Africa Standard Time",
        &["Africa/Johannesburg"],
        120,
        1970,
    ),
    (
        "W. Central Africa Standard Time",
        &["Africa/Lagos"],
        60,
        1970,
    ),
    ("SA Pacific Standard Time", &["America/Bogota"], -300, 1994),
    (
        "US Mountain Standard Time",
        &["America/Phoenix"],
        -420,
        1969,
    ),
    ("Hawaiian Standard Time", &["Pacific/Honolulu"], -600, 1948),
    (
        "AUS Central Standard Time",
        &["Australia/Darwin"],
        570,
        1970,
    ),
    (
        "E. Australia Standard Time",
        &["Australia/Brisbane"],
        600,
        1993,
    ),
];

fn numeric(zone: &str) -> Option<i32> {
    let upper = zone.to_ascii_uppercase();
    let raw = upper
        .strip_prefix("UTC")
        .or_else(|| upper.strip_prefix("GMT"))
        .unwrap_or(&upper);
    let (sign, clock) = if let Some(clock) = raw.strip_prefix('-') {
        (-1, clock)
    } else {
        (1, raw.strip_prefix('+')?)
    };
    let (h, m) = if let Some((h, m)) = clock.split_once(':') {
        (h, m)
    } else if clock.len() == 4 && clock.is_ascii() {
        clock.split_at(2)
    } else {
        (clock, "00")
    };
    if !(1..=2).contains(&h.len())
        || m.len() != 2
        || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hours = h.parse::<i32>().ok()?;
    let minutes = m.parse::<i32>().ok()?;
    let total = hours * 60 + minutes;
    (minutes < 60 && total <= 14 * 60).then_some(sign * total)
}

pub(super) fn offset(zone: &str, year: i32) -> Result<FixedOffset> {
    let zone = zone.trim();
    let minutes = FIXED
        .iter()
        .find_map(|&(name, aliases, minutes, first)| {
            (year >= first
                && (name.eq_ignore_ascii_case(zone)
                    || aliases.iter().any(|s| s.eq_ignore_ascii_case(zone))))
            .then_some(minutes)
        })
        .or_else(|| numeric(zone))
        .context(Skip("zone_rules"))?;
    FixedOffset::east_opt(minutes * 60).context(Skip("zone_rules"))
}

// Graph requires a named zone for a recurring event's civil start date.
pub(super) fn wire_zone(start: DateTime<FixedOffset>) -> Option<&'static str> {
    FIXED.iter().find_map(|&(name, _, minutes, first)| {
        (start.year() >= first && start.offset().local_minus_utc() == minutes * 60).then_some(name)
    })
}

// Prefer: outlook.timezone="UTC" converts the event boundaries, not the
// weekday, day of month, or startDate of the recurrence pattern. Empty
// recurrenceTimeZone inherits the event's ORIGINAL zone, not the viewer's.
pub(super) fn series_start(
    item: &Value,
    start: DateTime<FixedOffset>,
) -> Result<DateTime<FixedOffset>> {
    let range = &item["recurrence"]["range"];
    for field in [&range["recurrenceTimeZone"], &item["originalStartTimeZone"]] {
        if field.is_null() {
            continue;
        }
        let name = field.as_str().context(Skip("zone_rules"))?.trim();
        if !name.is_empty() {
            return Ok(start.with_timezone(&offset(name, start.year())?));
        }
    }
    Ok(start)
}
