//! Microsoft Graph v1.0 primary calendar. Requests describe only Graph traffic;
//! the account-bound transport must reject redirects and must not log cursors.
use super::*;
use serde_json::{json, Value};
use std::collections::HashSet;
use url::Url;

mod diagnostics;
use diagnostics::{report, Skip};
mod event;
mod session;
mod zones;
use event::{decode, encode};
pub(crate) use session::{calendar_direction, outlook_sync, scheduled, todo_summary, SyncPanel};
#[cfg(test)]
mod tests;

const DELTA: &str = "https://graph.microsoft.com/v1.0/me/calendarView/delta";
const EVENTS: &str = "https://graph.microsoft.com/v1.0/me/events";
const CREATE: &str = "https://graph.microsoft.com/v1.0/me/calendar/events";
const PREFER: &str = "IdType=\"ImmutableId\", outlook.timezone=\"UTC\"";

struct Request {
    method: &'static str,
    url: Url,
    if_match: Option<String>,
    prefer: &'static str,
    body: Value,
}
type Reply = (u16, Value);

struct Graph<F> {
    account: String,
    start: NaiveDate,
    end: NaiveDate,
    transport: F,
}

// A normal occurrence does not establish that the rest of its series is regular.
fn series_skip(item: &Value) -> Option<&'static str> {
    for (key, reason) in [
        ("exceptionOccurrences", "exception"),
        ("cancelledOccurrences", "cancelled_occurrence"),
    ] {
        if !item[key].is_null() && !item[key].as_array().is_some_and(Vec::is_empty) {
            return Some(reason);
        }
    }
    None
}

fn required<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .with_context(|| format!("missing or invalid Graph field: {key}"))
}

fn validate_etag(tag: &str) -> Result<()> {
    let tag = tag.strip_prefix("W/").unwrap_or(tag);
    ensure!(
        tag.strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .is_some_and(|s| {
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic() && b != b'"')
            }),
        "invalid Graph ETag"
    );
    Ok(())
}

fn event_url(id: &str) -> Result<Url> {
    item_url(EVENTS, id)
}

fn item_url(collection: &str, id: &str) -> Result<Url> {
    ensure!(
        !matches!(id, "" | "." | "..") && !id.chars().any(char::is_control),
        "invalid calendar event id"
    );
    let mut url = Url::parse(collection)?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid events path"))?
        .push(id);
    Ok(url)
}

fn is_calendar_delta(url: &Url) -> bool {
    url.as_str()
        .split_once('?')
        .is_some_and(|(base, q)| base.eq_ignore_ascii_case(DELTA) && !q.is_empty())
        && url.fragment().is_none()
}

fn continuation(raw: &str) -> Result<Url> {
    // The service owns the opaque query. Never follow a link to a different
    // authority, account or resource, including one loaded back from SQLite.
    ensure!(!raw.chars().any(char::is_control), "invalid Graph cursor");
    let url = Url::parse(raw)?;
    ensure!(is_calendar_delta(&url), "untrusted Graph calendar cursor");
    Ok(url)
}

impl<F: FnMut(Request) -> Result<Reply>> Graph<F> {
    fn get(&mut self, url: Url) -> Result<Reply> {
        (self.transport)(Request {
            method: "GET",
            url,
            if_match: None,
            prefer: PREFER,
            body: Value::Null,
        })
    }

    fn fetch(&mut self, id: &str, verify_removal: bool) -> Result<Option<Value>> {
        let (status, item) = self.get(event_url(id)?)?;
        if verify_removal && status == 404 && item["error"]["code"] == "ErrorItemNotFound" {
            return Ok(None);
        }
        ensure!(
            status == 200 && required(&item, "id")? == id,
            "Graph item lookup failed ({status})"
        );
        Ok(Some(item))
    }

    fn read_change(
        &mut self,
        item: &Value,
        masters: &mut HashSet<String>,
    ) -> Result<Option<Change>> {
        let id = required(item, "id")?;
        // Even reason=deleted can just mean the event moved out of the
        // calendarView window. Verify existence by immutable ID first.
        let fetched;
        let item = if let Some(marker) = item.get("@removed") {
            ensure!(marker["reason"] == "deleted", "unverified removal reason");
            let Some(existing) = self.fetch(id, true)? else {
                return Ok(Some(Change::Removed(id.into())));
            };
            fetched = existing;
            &fetched
        } else {
            item
        };
        if item["type"] == "exception"
            || (item["type"] == "occurrence" && item["isCancelled"] == true)
        {
            let parent = required(item, "seriesMasterId")?;
            masters.insert(parent.into());
            return Ok(Some(Change::Unsupported(
                parent.into(),
                if item["isCancelled"] == true {
                    "cancelled_occurrence"
                } else {
                    "exception"
                },
            )));
        }
        let master;
        let event = match required(item, "type")? {
            "occurrence" => {
                let parent = required(item, "seriesMasterId")?;
                if !masters.insert(parent.to_owned()) {
                    return Ok(None);
                }
                master = self
                    .fetch(parent, false)?
                    .context("missing series master")?;
                ensure!(master["type"] == "seriesMaster", "invalid series master");
                &master
            }
            "seriesMaster" => {
                if !masters.insert(id.to_owned()) {
                    return Ok(None);
                }
                item
            }
            _ => item,
        };
        let event_id = required(event, "id")?;
        validate_etag(required(event, "@odata.etag")?)?;
        if let Some(reason) = series_skip(event) {
            return Ok(Some(Change::Unsupported(event_id.into(), reason)));
        }
        if event["isCancelled"] == true {
            return Ok(Some(Change::Unsupported(event_id.into(), "cancelled")));
        }
        // Envelope and version errors fail the page; features we cannot
        // faithfully represent (e.g. a multi-weekday relative month) stay on Outlook.
        Ok(Some(match decode(event) {
            Ok(record) => Change::Put(record),
            Err(err) => Change::Unsupported(event_id.into(), Skip::code(&err)),
        }))
    }

    fn check_write(&mut self, id: &str, etag: &str) -> Result<Value> {
        validate_etag(etag)?;
        let item = self.fetch(id, false)?.context("event no longer exists")?;
        ensure!(
            required(&item, "@odata.etag")? == etag,
            "remote event changed"
        );
        ensure!(
            item["isOrganizer"] == true
                && item["isCancelled"] == false
                && series_skip(&item).is_none()
                && item["attendees"].as_array().is_some_and(Vec::is_empty)
                && matches!(
                    item["type"].as_str(),
                    Some("singleInstance" | "seriesMaster")
                ),
            "meeting or protected record cannot be modified"
        );
        Ok(item)
    }
}

impl<F: FnMut(Request) -> Result<Reply>> Peer for Graph<F> {
    fn scope(&self) -> (&str, &str) {
        (&self.account, "primary")
    }

    fn window_start(&self) -> Option<NaiveDate> {
        Some(self.start)
    }

    fn changes(&mut self, cursor: &str) -> Result<Option<Page>> {
        let url = if cursor.is_empty() {
            ensure!(self.start < self.end, "invalid calendar window");
            let mut url = Url::parse(DELTA)?;
            url.query_pairs_mut()
                .append_pair("startDateTime", &format!("{}T00:00:00Z", self.start))
                .append_pair("endDateTime", &format!("{}T00:00:00Z", self.end));
            url
        } else {
            continuation(cursor)?
        };
        let (status, data) = self.get(url)?;
        // Only the calendarView continuation can expire. Never follow a
        // server-supplied reset URL or interpret a failed item lookup this way.
        if status == 410 && !cursor.is_empty() {
            return Ok(None);
        }
        ensure!(status == 200, "Graph calendar delta failed ({status})");
        let (next, more) = match (data.get("@odata.nextLink"), data.get("@odata.deltaLink")) {
            (Some(n), None) => (n, true),
            (None, Some(d)) => (d, false),
            _ => anyhow::bail!("missing or ambiguous Graph continuation"),
        };
        let cursor = next.as_str().context("invalid Graph continuation")?;
        continuation(cursor)?;
        let entries = data["value"]
            .as_array()
            .context("invalid Graph calendar page")?;
        let mut masters = HashSet::new();
        let mut changes = Vec::new();
        for entry in entries {
            if let Some(change) = self.read_change(entry, &mut masters)? {
                changes.push(change);
            }
        }
        Ok(Some(Page {
            changes,
            cursor: cursor.to_owned(),
            more,
        }))
    }

    fn retry_skipped(&mut self, id: &str) -> Result<Option<Change>> {
        // Query the bound primary calendar, not an event moved elsewhere.
        let (status, item) = self.get(item_url(CREATE, id)?)?;
        if status == 404 && item["error"]["code"] == "ErrorItemNotFound" {
            return Ok(Some(Change::Unsupported(id.into(), "not_found")));
        }
        ensure!(
            status == 200 && required(&item, "id")? == id,
            "Graph skipped item lookup failed ({status})"
        );
        // A previously skipped ID can identify a whole series. Never
        // flatten a known exception into an ordinary recurring event.
        if !matches!(
            item["type"].as_str(),
            Some("seriesMaster" | "singleInstance")
        ) {
            return Ok(Some(Change::Unsupported(id.into(), "exception")));
        }
        self.read_change(&item, &mut HashSet::new())
    }

    fn send(&mut self, write: &Write) -> Result<Change> {
        let (method, url, if_match, body, spec) = match write {
            Write::Create { transaction, spec } => {
                let mut body = encode(spec)?;
                body["transactionId"] = json!(transaction);
                ("POST", Url::parse(CREATE)?, None, body, spec)
            }
            Write::Update { id, etag, spec } => {
                let before = self.check_write(id, etag)?;
                let body = event::patch(&before, spec)?;
                if body == json!({}) {
                    // The edit only changed the stored UTC offset.
                    return Ok(Change::Put(Remote {
                        spec: spec.clone(),
                        ..decode(&before)?
                    }));
                }
                ("PATCH", event_url(id)?, Some(etag.clone()), body, spec)
            }
            Write::Delete { id, etag } => {
                self.check_write(id, etag)?;
                let (status, _) = (self.transport)(Request {
                    method: "DELETE",
                    url: event_url(id)?,
                    if_match: Some(etag.clone()),
                    prefer: PREFER,
                    body: Value::Null,
                })?;
                ensure!(status == 204, "Graph delete not confirmed ({status})");
                return Ok(Change::Removed(id.clone()));
            }
        };
        let (status, reply) = (self.transport)(Request {
            method,
            url,
            if_match,
            prefer: PREFER,
            body,
        })?;
        let expected = if method == "POST" { 201 } else { 200 };
        ensure!(
            status == expected,
            "Graph {method} not confirmed ({status})"
        );
        let mut remote = decode(&reply)?;
        ensure!(
            encode(&remote.spec)? == encode(spec)?,
            "Graph returned different event fields"
        );
        remote.spec = spec.clone();
        Ok(Change::Put(remote))
    }
}
