//! Lossless subset of Outlook's event resource. Dates on all-day items are civil
//! coordinates; timed requests ask Graph to return UTC, not the machine's zone.
use super::*;
use chrono::Timelike;

mod rule;

fn timestamp(value: NaiveDateTime, zone: &str) -> Value {
    json!({"dateTime":value.format("%Y-%m-%dT%H:%M:%S").to_string(),"timeZone":zone})
}

pub(super) fn encode(spec: &str) -> Result<Value> {
    let event = Event::parse(spec)?;
    let (start, end, zone) = if event.repeat.once() {
        (
            event.start.naive_utc(),
            event
                .finish(event.start)
                .context(Skip("zone_rules"))?
                .naive_utc(),
            "UTC",
        )
    } else {
        let (start, zone) = if let Some(zone) = event.zone {
            (event.start.naive_local(), zones::wire_name(zone))
        } else if let Some(zone) = zones::wire_zone(event.start) {
            (event.start.naive_local(), zone)
        } else {
            ensure!(
                event.start.date_naive() == event.start.naive_utc().date()
                    || event.repeat.can_shift_date(),
                Skip("zone_rules")
            );
            (event.start.naive_utc(), "UTC")
        };
        (start, start + event.duration, zone)
    };
    ensure!(
        (1..=9999).contains(&start.year()) && (1..=9999).contains(&end.year()),
        "date outside Outlook range"
    );
    let categories: Vec<_> = event
        .category
        .into_iter()
        .map(|c| format!("robotou:{}", c.0))
        .collect();
    let mut data = json!({"subject":event.title, "isAllDay":event.all_day,
        "start":timestamp(start,zone),"end":timestamp(end,zone),"categories":categories,
        "isReminderOn":event.alert.is_some(),"recurrence":rule::encode(&event.repeat,start.date(),zone)});
    if let Some(minutes) = event.alert {
        data["reminderMinutesBeforeStart"] = json!(minutes);
    }
    Ok(data)
}

fn time(value: &Value, all_day: bool) -> Result<DateTime<FixedOffset>> {
    let zone = required(value, "timeZone")?;
    let t = NaiveDateTime::parse_from_str(required(value, "dateTime")?, "%Y-%m-%dT%H:%M:%S%.f")?;
    ensure!(
        t.second() == 0 && t.nanosecond() == 0 && (!all_day || t.time() == chrono::NaiveTime::MIN),
        Skip(if all_day { "all_day" } else { "precision" })
    );
    if all_day {
        return Ok(t.and_utc().fixed_offset());
    }
    zones::local(zone, t)
}

fn category(label: &str) -> Option<&'static (&'static str, &'static str, Color)> {
    let name = label.strip_prefix("robotou:")?;
    CATEGORIES.iter().find(|c| c.0 == name)
}

fn categories(item: &Value) -> Result<Vec<&str>> {
    item["categories"]
        .as_array()
        .context("missing categories")?
        .iter()
        .map(|s| s.as_str().context("invalid category"))
        .collect()
}

pub(super) fn decode(item: &Value) -> Result<Remote> {
    let id = required(item, "id")?;
    let etag = required(item, "@odata.etag")?;
    validate_etag(etag)?;
    Ok(Remote {
        id: id.to_owned(),
        etag: etag.to_owned(),
        spec: decode_fields(item)?,
        transaction: item["transactionId"].as_str().map(str::to_owned),
    })
}

// Diagnostic projections only need the event fields. Import and write
// receipts still go through decode() and require a valid resource version.
pub(super) fn decode_fields(item: &Value) -> Result<String> {
    let subject = required(item, "subject").context(Skip("title"))?;
    ensure!(
        !subject.contains('|') && subject.trim() == subject,
        Skip("title")
    );
    let all_day = item["isAllDay"].as_bool().context("missing isAllDay")?;
    if all_day {
        ensure!(
            item["start"]["timeZone"] == item["end"]["timeZone"],
            Skip("all_day")
        );
    }
    let start = time(&item["start"], all_day)?;
    let end = time(&item["end"], all_day)?;
    ensure!(end > start, Skip("duration"));
    let (start, zone) = if !all_day && item["type"] == "seriesMaster" {
        zones::series_start(item, start)?
    } else {
        (start, None)
    };
    let duration = if let Some(zone) = zone {
        let wall_end = end.with_timezone(&zone).naive_local();
        ensure!(named_time(zone, wall_end) == Some(end), Skip("zone_rules"));
        wall_end - start.naive_local()
    } else {
        end - start
    };
    ensure!(duration > TimeDelta::zero(), Skip("duration"));
    let repeat = rule::decode(item, start.date_naive())?;
    let alert = if item["isReminderOn"]
        .as_bool()
        .context("missing reminder state")?
    {
        Some(
            item["reminderMinutesBeforeStart"]
                .as_i64()
                .filter(|n| (0..1440).contains(n))
                .context(Skip("reminder"))?,
        )
    } else {
        None
    };
    let labels = categories(item).context(Skip("category"))?;
    let mut owned = labels.into_iter().filter_map(category);
    let category = owned.next();
    ensure!(owned.next().is_none(), Skip("category"));
    let event = Event {
        start,
        duration,
        zone,
        all_day,
        category,
        title: subject.to_owned(),
        repeat,
        alert,
    };
    // Reuse the same range, duration and reminder limits as the editor.
    Ok(Event::parse(&event.draft())
        .context(Skip("duration"))?
        .draft())
}

// Only PATCH changed, represented fields. In particular, a title change must
// not replace a user's body, location, foreign categories or recurrence.
pub(super) fn patch(before: &Value, spec: &str) -> Result<Value> {
    let old = encode(&decode(before)?.spec)?;
    let mut data = encode(spec)?;
    let fields = data.as_object_mut().context("invalid calendar payload")?;
    fields.retain(|k, v| old[k] != *v);
    if let Some(Value::Array(ours)) = fields.get_mut("categories") {
        let mut merged: Vec<_> = categories(before)?
            .into_iter()
            .filter(|c| category(c).is_none())
            .map(Value::from)
            .collect();
        merged.append(ours);
        *ours = merged;
    }
    Ok(data)
}
