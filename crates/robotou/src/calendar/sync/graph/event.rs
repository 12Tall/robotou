//! Lossless subset of Outlook's event resource. Dates on all-day items are civil
//! coordinates; timed requests ask Graph to return UTC, not the machine's zone.
use super::*;
use chrono::Timelike;

fn weekday(date: NaiveDate) -> String {
    date.format("%A").to_string().to_ascii_lowercase()
}

fn recurrence(rule: &str, start: NaiveDate, zone: &str) -> Value {
    let pattern = match rule {
        "daily" => json!({"type":"daily","interval":1}),
        "weekly" => {
            json!({"type":"weekly","interval":1,"daysOfWeek":[weekday(start)],"firstDayOfWeek":"monday"})
        }
        "monthly" => json!({"type":"absoluteMonthly","interval":1,"dayOfMonth":start.day()}),
        "yearly" => {
            json!({"type":"absoluteYearly","interval":1,"month":start.month(),"dayOfMonth":start.day()})
        }
        _ => return Value::Null,
    };
    json!({"pattern":pattern,"range":{"type":"noEnd","startDate":start.to_string(),"recurrenceTimeZone":zone}})
}

fn timestamp(value: NaiveDateTime, zone: &str) -> Value {
    json!({"dateTime":value.format("%Y-%m-%dT%H:%M:%S").to_string(),"timeZone":zone})
}

pub(super) fn encode(spec: &str) -> Result<Value> {
    let event = Event::parse(spec)?;
    let (start, zone) = match event.repeat.as_str() {
        "once" => (event.start.naive_utc(), "UTC"),
        rule => match zones::wire_zone(event.start) {
            Some(zone) => (event.start.naive_local(), zone),
            // With no matching fixed Graph zone, UTC is lossless for
            // daily/weekly repeats, but not if it shifts the month-day.
            None if matches!(rule, "daily" | "weekly")
                || event.start.date_naive() == event.start.naive_utc().date() =>
            {
                (event.start.naive_utc(), "UTC")
            }
            None => anyhow::bail!(Skip("zone_rules")),
        },
    };
    let end = start + event.duration;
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
        "isReminderOn":event.alert.is_some(),"recurrence":recurrence(&event.repeat,start.date(),zone)});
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
    zones::offset(zone, t.year())?
        .from_local_datetime(&t)
        .single()
        .context(Skip("zone_rules"))
}

fn repeat(item: &Value, start: NaiveDate) -> Result<&'static str> {
    let rec = &item["recurrence"];
    match required(item, "type")? {
        "singleInstance" if rec.is_null() => return Ok("once"),
        "seriesMaster" => {}
        _ => anyhow::bail!(Skip("recurrence")),
    }
    let range = &rec["range"];
    let pattern = &rec["pattern"];
    ensure!(
        range["type"] == "noEnd"
            && range["startDate"] == start.to_string()
            && pattern["interval"] == 1,
        Skip("range")
    );
    match required(pattern, "type")? {
        "daily" => Ok("daily"),
        "weekly" if pattern["daysOfWeek"] == json!([weekday(start)]) => Ok("weekly"),
        "absoluteMonthly" if pattern["dayOfMonth"] == start.day() => Ok("monthly"),
        "absoluteYearly"
            if pattern["dayOfMonth"] == start.day() && pattern["month"] == start.month() =>
        {
            Ok("yearly")
        }
        _ => anyhow::bail!(Skip("recurrence")),
    }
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
    let start = if !all_day && item["type"] == "seriesMaster" {
        zones::series_start(item, start)?
    } else {
        start
    };
    let rule = repeat(item, start.date_naive())?;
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
        duration: end - start,
        all_day,
        category,
        title: subject.to_owned(),
        repeat: rule.to_owned(),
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
