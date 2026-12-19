//! Translate only patterns that can be represented by the local civil rule.
use super::*;
use crate::calendar::recurrence::Ordinal;
use chrono::Weekday;

fn weekday(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "monday",
        Weekday::Tue => "tuesday",
        Weekday::Wed => "wednesday",
        Weekday::Thu => "thursday",
        Weekday::Fri => "friday",
        Weekday::Sat => "saturday",
        Weekday::Sun => "sunday",
    }
}

pub(super) fn encode(rule: &Rule, start: NaiveDate, zone: &str) -> Value {
    let mut pattern = match &rule.pattern {
        Pattern::Once => return Value::Null,
        Pattern::Daily => json!({"type":"daily"}),
        Pattern::Weekly { days, first } => {
            let days = if days.is_empty() {
                vec![weekday(start.weekday())]
            } else {
                days.iter().copied().map(weekday).collect()
            };
            json!({"type":"weekly","daysOfWeek":days,"firstDayOfWeek":weekday(*first)})
        }
        Pattern::Monthly(None) => json!({"type":"absoluteMonthly","dayOfMonth":start.day()}),
        Pattern::Yearly(None) => {
            json!({"type":"absoluteYearly","month":start.month(),"dayOfMonth":start.day()})
        }
        Pattern::Monthly(Some(n)) => {
            json!({"type":"relativeMonthly","index":n.name(),"daysOfWeek":[weekday(start.weekday())]})
        }
        Pattern::Yearly(Some(n)) => {
            json!({"type":"relativeYearly","month":start.month(),"index":n.name(),"daysOfWeek":[weekday(start.weekday())]})
        }
    };
    pattern["interval"] = json!(rule.interval);
    let mut range = match rule.limit {
        Limit::Forever => json!({"type":"noEnd"}),
        Limit::Count(n) => json!({"type":"numbered","numberOfOccurrences":n}),
        Limit::Through(end) => json!({"type":"endDate","endDate":end.to_string()}),
    };
    range["startDate"] = json!(start.to_string());
    range["recurrenceTimeZone"] = json!(zone);
    json!({"pattern":pattern,"range":range})
}

fn day(value: &Value) -> Result<Weekday> {
    let name = value.as_str().context(Skip("recurrence"))?;
    let day = name.parse().ok().context(Skip("recurrence"))?;
    ensure!(weekday(day) == name, Skip("recurrence"));
    Ok(day)
}

fn positive(value: &Value) -> Result<u32> {
    value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0)
        .context(Skip("range"))
}

pub(super) fn decode(item: &Value, start: NaiveDate) -> Result<Rule> {
    let rec = &item["recurrence"];
    match required(item, "type")? {
        "singleInstance" if rec.is_null() => return Rule::parse("once", start),
        "seriesMaster" => {}
        _ => anyhow::bail!(Skip("recurrence")),
    }
    let range = &rec["range"];
    let p = &rec["pattern"];
    ensure!(range["startDate"] == start.to_string(), Skip("range"));
    let interval = positive(&p["interval"])?;
    let limit = match required(range, "type")? {
        "noEnd" => Limit::Forever,
        "numbered" => Limit::Count(positive(&range["numberOfOccurrences"])?),
        "endDate" => Limit::Through(required(range, "endDate")?.parse().context(Skip("range"))?),
        _ => anyhow::bail!(Skip("range")),
    };
    let pattern = match required(p, "type")? {
        "daily" => Pattern::Daily,
        "weekly" => {
            let names = p["daysOfWeek"].as_array().context(Skip("recurrence"))?;
            ensure!((1..=7).contains(&names.len()), Skip("recurrence"));
            let days = names.iter().map(day).collect::<Result<Vec<_>>>()?;
            let first = p
                .get("firstDayOfWeek")
                .map(day)
                .transpose()?
                .unwrap_or(Weekday::Sun);
            Pattern::Weekly { days, first }
        }
        "absoluteMonthly" if p["dayOfMonth"] == start.day() => Pattern::Monthly(None),
        "absoluteYearly" if p["dayOfMonth"] == start.day() && p["month"] == start.month() => {
            Pattern::Yearly(None)
        }
        kind @ ("relativeMonthly" | "relativeYearly") => {
            ensure!(
                p["daysOfWeek"] == json!([weekday(start.weekday())]),
                Skip("recurrence")
            );
            let n = Ordinal::parse(required(p, "index")?).context(Skip("recurrence"))?;
            if kind == "relativeMonthly" {
                Pattern::Monthly(Some(n))
            } else {
                ensure!(p["month"] == start.month(), Skip("recurrence"));
                Pattern::Yearly(Some(n))
            }
        }
        _ => anyhow::bail!(Skip("recurrence")),
    };
    // Apply the editor's anchor, interval and count validation, and canonicalize
    // weekday order before comparing a Graph echo to a local draft.
    Rule::new(pattern, interval, limit, start).context(Skip("range"))
}
