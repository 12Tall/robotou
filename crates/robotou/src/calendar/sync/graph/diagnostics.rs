//! Skip reports contain counts and fixed labels only. Never print subjects,
//! remote IDs, response bodies, delta links or database-provided text.
use super::*;
use std::collections::BTreeMap;

type Counts = BTreeMap<String, i64>;

#[derive(Debug)]
pub(super) struct Skip(pub(super) &'static str);

impl Skip {
    pub(super) fn code(error: &anyhow::Error) -> &'static str {
        error.downcast_ref::<Self>().map_or("fields", |s| s.0)
    }
}
impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(label(self.0))
    }
}
impl std::error::Error for Skip {}

fn label(code: &str) -> &'static str {
    match code {
        "legacy" => tr("Previous version did not record a reason"),
        "cancelled" | "cancelled_occurrence" => tr("Cancelled event or occurrence"),
        "exception" => tr("Edited occurrence in a recurring series"),
        "title" => tr("Empty title or title incompatible with the event form"),
        "reminder" => tr("Reminder outside the supported 0-1439 minutes"),
        "range" => tr("Unsupported recurrence range, start date or interval"),
        "recurrence" => tr("Unsupported recurrence pattern or event type"),
        "timezone" => tr("Non-UTC event or recurrence time zone"),
        "zone_rules" => tr("Unknown time zone or variable offset (including daylight saving)"),
        "all_day" => tr("All-day boundaries are not matching local midnights"),
        "precision" => tr("Event time includes seconds or fractions"),
        "duration" => tr("Invalid or unsupported event dates or duration"),
        "category" => tr("Incompatible event categories"),
        "not_found" => tr("Event not found; no deletion performed"),
        "decodable" => tr("Current event is readable; original cause not established"),
        _ => tr("Missing or invalid event fields"),
    }
}

pub(super) fn stored_reasons(db: &Connection) -> Result<Counts> {
    let query = if has_skip_reason(db)? {
        "SELECT coalesce(reason,'legacy'),count(*) FROM sync_unsupported GROUP BY 1"
    } else {
        "SELECT 'legacy',count(*) FROM sync_unsupported HAVING count(*)>0"
    };
    let mut stmt = db.prepare(query)?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn print_counts(reasons: &Counts) {
    for (reason, count) in reasons {
        eprintln!("  {}: {count}", label(reason));
    }
}

pub(super) fn report(db: &Connection) -> Result<bool> {
    let (summary, skipped) = summary(db)?;
    eprintln!("{summary}");
    Ok(skipped)
}

pub(super) fn summary(db: &Connection) -> Result<(String, bool)> {
    let linked: i64 = db.query_row(
        "SELECT count(*) FROM sync_link JOIN events ON id=local_id WHERE remote_id IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    let reasons = stored_reasons(db)?;
    let mut text = format!(
        "{}: {linked}\n{}: {}",
        tr("Local events linked to Outlook"),
        tr("Unsupported or cancelled Outlook events (not synchronized)"),
        reasons.values().sum::<i64>()
    );
    for (reason, count) in &reasons {
        text.push_str(&format!("\n  {}: {count}", label(reason)));
    }
    Ok((text, !reasons.is_empty()))
}

impl<F: FnMut(Request) -> Result<Reply>> Graph<F> {
    // Re-evaluate only the saved IDs. Do not invoke receive(), bind(), or
    // delta sync here, even if an event now decodes or has disappeared.
    pub(super) fn diagnose(&mut self, db: &Connection) -> Result<Counts> {
        let (account, folder) = self.scope();
        let bound: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_scope WHERE account=? AND folder=?)",
            [account, folder],
            |r| r.get(0),
        )?;
        ensure!(
            bound,
            "{}",
            tr("This is not the calendar bound to this profile.")
        );
        let ids = db
            .prepare("SELECT remote_id FROM sync_unsupported ORDER BY remote_id")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut counts = Counts::new();
        for id in ids {
            let mut url = event_url(&id)?;
            url.query_pairs_mut().append_pair(
                "$select",
                "id,subject,type,isCancelled,isAllDay,start,end,originalStartTimeZone,recurrence,isReminderOn,reminderMinutesBeforeStart,categories",
            );
            let (status, item) = self.get(url)?;
            let reason = if status == 404 && item["error"]["code"] == "ErrorItemNotFound" {
                "not_found"
            } else {
                ensure!(
                    status == 200 && required(&item, "id")? == id,
                    "Graph item lookup failed ({status})"
                );
                if item["isCancelled"] == true {
                    "cancelled"
                } else if item["type"] == "exception" {
                    "exception"
                } else {
                    match event::decode_fields(&item) {
                        Ok(_) => "decodable",
                        Err(error) => Skip::code(&error),
                    }
                }
            };
            *counts.entry(reason.into()).or_default() += 1;
        }
        Ok(counts)
    }

    pub(super) fn print_diagnosis(&mut self, db: &Connection) -> Result<()> {
        let counts = self.diagnose(db)?;
        eprintln!(
            "{}",
            tr("Current Outlook data (read-only; no changes made):")
        );
        print_counts(&counts);
        Ok(())
    }
}
