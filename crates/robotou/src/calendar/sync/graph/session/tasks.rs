//! Microsoft To Do default list. A complete, bounded snapshot is read before
//! applying any changes. Missing objects require an independent item lookup.
//! Never automatically replay an ambiguous create: first look for its nonce
//! across the entire list, then allow a separately reviewed manual retry.
use super::*;
use std::collections::BTreeMap;
#[cfg(test)]
mod tests;

const LISTS: &str = "https://graph.microsoft.com/v1.0/me/todo/lists";
const APP: &str = "robotou";
type Transport<'a> = dyn FnMut(Request) -> Result<Reply> + 'a;

/// Only the transport can prove that no create payload was handed off.
/// An ordinary I/O error (including a timeout) is not proof of non-delivery.
#[derive(Debug)]
pub(super) struct NotSent;
impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Microsoft request not sent")
    }
}
impl std::error::Error for NotSent {}

pub(super) fn rejected(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 412 | 413 | 415 | 422 | 429)
}

fn request(method: &'static str, url: Url, if_match: Option<String>, body: Value) -> Request {
    Request {
        method,
        url,
        if_match,
        body,
        prefer: "outlook.timezone=\"UTC\"",
    }
}

fn pages(transport: &mut Transport<'_>, mut url: Url) -> Result<Vec<Value>> {
    let initial = url.clone();
    let mut visited = HashSet::new();
    let mut all = Vec::new();
    loop {
        ensure!(
            url.origin() == initial.origin()
                && url.path() == initial.path()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && visited.len() < 1000
                && visited.insert(url.clone()),
            "invalid task pagination"
        );
        let (status, mut page) = transport(request("GET", url, None, Value::Null))?;
        ensure!(status == 200, "task list unavailable");
        let Value::Array(values) = page["value"].take() else {
            anyhow::bail!("missing task list")
        };
        ensure!(all.len() + values.len() <= 20000, "task list too large");
        all.extend(values);
        if page["@odata.nextLink"].is_null() {
            return Ok(all);
        }
        url = Url::parse(required(&page, "@odata.nextLink")?)?;
    }
}

pub(super) fn default_list(transport: &mut Transport<'_>) -> Result<(String, String)> {
    let mut lists = pages(transport, Url::parse(LISTS)?)?
        .into_iter()
        .filter(|v| v["wellknownListName"] == "defaultList");
    let list = lists.next().context("no default task list")?;
    ensure!(
        lists.next().is_none() && list["isShared"] != true && list["isOwner"] != false,
        "invalid task list"
    );
    Ok((
        required(&list, "id")?.into(),
        required(&list, "displayName")?.into(),
    ))
}

pub(super) fn bind_list(db: &Connection, id: &str, enroll: bool) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    if enroll {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS todo_scope(singleton INTEGER PRIMARY KEY CHECK(singleton=1),list TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS todo_trash(local INTEGER PRIMARY KEY, remote TEXT NOT NULL, snapshot TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS todo_link(local INTEGER PRIMARY KEY,remote TEXT UNIQUE,base TEXT,tag TEXT,
              nonce TEXT UNIQUE NOT NULL,sent TEXT);
          CREATE TRIGGER IF NOT EXISTS todo_track AFTER INSERT ON tasks BEGIN
              INSERT INTO todo_link(local,nonce) VALUES(NEW.id,lower(hex(randomblob(16))));
          END;")?;
        tx.execute("INSERT OR IGNORE INTO todo_scope VALUES(1,?)", [id])?;
    }
    ensure!(
        !id.is_empty()
            && tx.query_row("SELECT list FROM todo_scope WHERE singleton=1", [], |r| {
                r.get::<_, String>(0)
            })? == id,
        "task list changed"
    );
    tx.commit()?;
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Clone)]
struct Task {
    title: String,
    due: Option<String>,
    priority: i64,
    done: bool,
    note: String,
}
impl Task {
    fn validate(&self) -> Result<()> {
        for s in [&self.title, &self.note] {
            ensure!(
                s.trim() == s
                    && !s.contains('|')
                    && !s.chars().any(char::is_control)
                    && s.len() <= 2048,
                "unsupported text"
            );
        }
        ensure!(
            !self.title.is_empty() && (1..=3).contains(&self.priority),
            "invalid task"
        );
        if let Some(day) = &self.due {
            let date = day.parse::<NaiveDate>()?;
            ensure!(
                day.len() == 10 && !day.starts_with("0000") && date.to_string() == *day,
                "invalid due date"
            );
        }
        Ok(())
    }
    fn decode(item: &Value) -> Result<Self> {
        ensure!(
            item.get("dueDateTime").is_some()
                && item.get("recurrence").is_some()
                && item["recurrence"].is_null()
                && item["isReminderOn"] == false
                && item["body"]["contentType"] == "text",
            "unsupported task"
        );
        let due = if item["dueDateTime"].is_null() {
            None
        } else {
            let d = &item["dueDateTime"];
            let time = required(d, "dateTime")?
                .trim_end_matches('Z')
                .parse::<NaiveDateTime>()?;
            ensure!(
                time.time() == chrono::NaiveTime::MIN && required(d, "timeZone")? == "UTC",
                "unsupported due time"
            );
            Some(time.date().to_string())
        };
        let task = Self {
            title: required(item, "title")?.into(),
            due,
            priority: match required(item, "importance")? {
                "high" => 1,
                "normal" => 2,
                "low" => 3,
                _ => anyhow::bail!("importance"),
            },
            done: match required(item, "status")? {
                "completed" => true,
                "notStarted" => false,
                _ => anyhow::bail!("task status"),
            },
            note: item["body"]["content"]
                .as_str()
                .context("missing task note")?
                .into(),
        };
        task.validate()?;
        Ok(task)
    }
    fn fields(&self) -> Value {
        json!({"title":self.title,"body":{"contentType":"text","content":self.note},
            "dueDateTime":self.due.as_ref().map(|d|json!({"dateTime":format!("{d}T00:00:00"),"timeZone":"UTC"})),
            "importance":match self.priority{1=>"high",3=>"low",_=>"normal"},
            "status":if self.done{"completed"}else{"notStarted"}})
    }
    fn store(&self, db: &Connection, local: Option<i64>) -> Result<i64> {
        let id = if let Some(id) = local {
            changed(db.execute(
                "UPDATE tasks SET title=?,due=?,priority=?,done=?,revision=revision+1 WHERE id=?",
                params![self.title, self.due, self.priority, self.done, id],
            )?)?;
            id
        } else {
            db.execute(
                "INSERT INTO tasks(title,due,priority,done,tags) VALUES(?,?,?,?,'')",
                params![self.title, self.due, self.priority, self.done],
            )?;
            db.last_insert_rowid()
        };
        db.execute("INSERT INTO task_info(task_id,note) VALUES(?,?) ON CONFLICT(task_id) DO UPDATE SET note=excluded.note",params![id,self.note])?;
        Ok(id)
    }
}

#[derive(PartialEq, Eq)]
struct Link {
    id: i64,
    remote: Option<String>,
    base: Option<Task>,
    tag: Option<String>,
    nonce: String,
    sent: Option<Task>,
    local: Option<Task>,
    protected: bool,
}
fn link(db: &Connection, id: i64) -> Result<Link> {
    let (remote, base, tag, nonce, sent) = db.query_row(
        "SELECT remote,base,tag,nonce,sent FROM todo_link WHERE local=?",
        [id],
        |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        },
    )?;
    let row=db.query_row("SELECT t.title,t.due,t.priority,t.done,coalesce(i.note,''),
        i.parent_id IS NOT NULL OR coalesce(i.list_name,'')<>'' OR EXISTS(SELECT 1 FROM task_timing WHERE task_id=t.id AND
        (rule<>'once' OR clock IS NOT NULL OR lead IS NOT NULL OR snooze IS NOT NULL))
        OR EXISTS(SELECT 1 FROM task_info WHERE parent_id=t.id)
        FROM tasks t LEFT JOIN task_info i ON i.task_id=t.id WHERE t.id=?",[id],|r|Ok((Task{
            title:r.get(0)?,due:r.get(1)?,priority:r.get(2)?,done:r.get(3)?,note:r.get(4)?
        },r.get::<_,bool>(5)?))).optional()?;
    let protected = row
        .as_ref()
        .is_some_and(|(task, private)| *private || task.validate().is_err());
    Ok(Link {
        id,
        remote,
        base: base.as_deref().map(serde_json::from_str).transpose()?,
        tag,
        nonce,
        sent: sent.as_deref().map(serde_json::from_str).transpose()?,
        local: row.map(|r| r.0),
        protected,
    })
}
fn ack(db: &Connection, id: i64, remote: &str, tag: &str, task: &Task) -> Result<()> {
    changed(db.execute(
        "UPDATE todo_link SET remote=?,tag=?,base=?,sent=NULL WHERE local=?",
        params![remote, tag, serde_json::to_string(task)?, id],
    )?)
}

fn forget(db: &Connection, id: i64) -> Result<()> {
    changed(db.execute("DELETE FROM todo_link WHERE local=?", [id])?)
}
fn proposal(
    ui: Option<&dyn Dialog>,
    question: &str,
    local: Option<&Task>,
    remote: Option<&Task>,
) -> Result<bool> {
    let Some(ui) = ui else { return Ok(false) };
    let describe = |value: Option<&Task>| {
        value
            .map(|t| t.fields().to_string())
            .unwrap_or_else(|| tr("(deleted)").into())
    };
    ui.ask(format!(
        "robotou: {}\nMicrosoft To Do: {}\n{}",
        describe(local),
        describe(remote),
        tr(question)
    ))
}

// A move out of this list can also look like a removal. Never erase an
// offline edit or local-only metadata, even with a matching Graph baseline.
fn review_removal(db: &Connection, row: &Link, ui: Option<&dyn Dialog>) -> Result<bool> {
    let id = row.id;
    if row.local.is_none() {
        forget(db, id)?;
        return Ok(true);
    }
    let pristine = |db: &Connection| -> Result<bool> {
        Ok(!row.protected && row.local==row.base && db.query_row(
            "SELECT tags='' AND NOT EXISTS(SELECT 1 FROM task_timing WHERE task_id=tasks.id) FROM tasks WHERE id=?",
            [id],|r|r.get::<_,bool>(0))?)
    };
    let remove = pristine(db)? && proposal(ui,
        "Task no longer in this list. Remove the unchanged local copy and retain a recovery snapshot?",
        row.local.as_ref(),None)?;
    if !remove
        && !proposal(
            ui,
            "Cloud task removed. Keep the local copy private?",
            row.local.as_ref(),
            None,
        )?
    {
        return Ok(false);
    }
    let tx = db.unchecked_transaction()?;
    ensure!(link(&tx, id)? == *row, "stale proposal");
    if remove {
        ensure!(pristine(&tx)?, "local task changed");
        tx.execute(
            "INSERT INTO todo_trash(local,remote,snapshot) VALUES(?,?,?)",
            params![id, row.remote, serde_json::to_string(&row.local)?],
        )?;
        tx.execute("DELETE FROM task_info WHERE task_id=?", [id])?;
        changed(tx.execute("DELETE FROM tasks WHERE id=?", [id])?)?;
    }
    forget(&tx, id)?;
    tx.commit()?;
    Ok(true)
}

fn review_conflict(
    db: &Connection,
    row: &Link,
    remote: &str,
    tag: &str,
    cloud: &Task,
    ui: Option<&dyn Dialog>,
) -> Result<bool> {
    if !proposal(
        ui,
        "Keep the local version private and track the Microsoft task separately?",
        row.local.as_ref(),
        Some(cloud),
    )? {
        return Ok(false);
    }
    let tx = db.unchecked_transaction()?;
    ensure!(link(&tx, row.id)? == *row, "stale proposal");
    forget(&tx, row.id)?;
    let new = cloud.store(&tx, None)?;
    ack(&tx, new, remote, tag, cloud)?;
    tx.commit()?;
    Ok(true)
}

fn marker(item: &Value) -> Option<&str> {
    item["linkedResources"].as_array()?.iter().find_map(|v| {
        if v["applicationName"] != APP {
            return None;
        }
        v["externalId"].as_str()?.strip_prefix("robotou-")
    })
}
fn verified(item: &Value) -> Result<(&str, Task)> {
    let tag = required(item, "@odata.etag")?;
    validate_etag(tag)?;
    Ok((tag, Task::decode(item)?))
}

pub(super) fn run(
    db: &Connection,
    list: &str,
    transport: &mut Transport<'_>,
    upload: bool,
    ui: Option<&dyn Dialog>,
) -> Result<bool> {
    bind_list(db, list, false)?;
    let mut collection = item_url(LISTS, list)?;
    collection.path_segments_mut().unwrap().push("tasks");
    let mut query = collection.clone();
    query
        .query_pairs_mut()
        .append_pair("$expand", "linkedResources");
    let mut items = BTreeMap::new();
    let mut markers = BTreeMap::new();
    let mut duplicates = HashSet::new();
    for item in pages(transport, query)? {
        let id = required(&item, "id")?.to_owned();
        if let Some(nonce) = marker(&item) {
            if markers.insert(nonce.to_owned(), id.clone()).is_some() {
                duplicates.insert(nonce.to_owned());
            }
        }
        ensure!(items.insert(id, item).is_none(), "duplicate task");
    }
    let ids = db
        .prepare("SELECT local FROM todo_link ORDER BY local")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // A delayed original may appear alongside a user-approved retry. Do not
    // guess which one to track or let that pair stall the rest of the list.
    let mut pending = !duplicates.is_empty();
    for id in ids {
        let mut row = link(db, id)?;
        if duplicates.contains(&row.nonce) {
            continue;
        }
        if let Some(sent) = &row.sent {
            let Some(remote) = markers.get(&row.nonce) else {
                pending |= !upload
                    || ui.is_none()
                    || row.protected
                    || row.local.is_none()
                    || !send(db, &row, &collection, transport, ui)?;
                continue;
            };
            let item = items.get(remote).context("invalid receipt")?;
            let Ok((tag, cloud)) = verified(item) else {
                pending = true;
                items.remove(remote);
                continue;
            };
            // Retries reuse the marker, even if the payload changed. A late
            // original is not proof that the latest attempt reached Graph.
            if &cloud != sent && row.local.as_ref() != Some(&cloud) {
                pending |= row.protected || !review_conflict(db, &row, remote, tag, &cloud, ui)?;
                items.remove(remote);
                continue;
            }
            ack(db, id, remote, tag, &cloud)?;
            row = link(db, id)?;
        }
        let Some(remote) = row.remote.as_deref() else {
            if row.local.is_none() {
                forget(db, id)?;
            } else if !row.protected {
                pending |= !upload || !send(db, &row, &collection, transport, ui)?;
            }
            continue;
        };
        let item = if let Some(item) = items.remove(remote) {
            item
        } else {
            let url = item_url(collection.as_str(), remote)?;
            let (status, item) = transport(request("GET", url, None, Value::Null))?;
            if status == 404 && item["error"]["code"] == "ErrorItemNotFound" {
                pending |= !review_removal(db, &row, ui)?;
                continue;
            }
            ensure!(
                status == 200 && required(&item, "id")? == remote,
                "unverified task"
            );
            item
        };
        let Ok((tag, cloud)) = verified(&item) else {
            pending = true;
            continue;
        };
        if row.protected {
            pending = true;
            continue;
        }
        let base = row.base.as_ref().context("no task baseline")?;
        if row.local.as_ref() == Some(base) || row.local.as_ref() == Some(&cloud) {
            let tx = db.unchecked_transaction()?;
            ensure!(link(&tx, id)? == row, "task changed");
            if row.local.as_ref() != Some(&cloud) {
                cloud.store(&tx, Some(id))?;
            }
            ack(&tx, id, remote, tag, &cloud)?;
            tx.commit()?;
        } else if cloud == *base && row.tag.as_deref() == Some(tag) {
            pending |= !upload || !send(db, &row, &collection, transport, ui)?;
        } else {
            pending |= !review_conflict(db, &row, remote, tag, &cloud, ui)?;
        }
    }
    let tx = db.unchecked_transaction()?;
    for (remote, item) in items {
        if marker(&item).is_some_and(|nonce| duplicates.contains(nonce)) {
            continue;
        }
        if let Ok((tag, cloud)) = verified(&item) {
            let id = cloud.store(&tx, None)?;
            ack(&tx, id, &remote, tag, &cloud)?;
        } else {
            pending = true
        }
    }
    tx.commit()?;
    Ok(pending)
}

fn send(
    db: &Connection,
    row: &Link,
    collection: &Url,
    transport: &mut Transport<'_>,
    ui: Option<&dyn Dialog>,
) -> Result<bool> {
    let (method, url, body) = match (&row.remote, &row.local) {
        (Some(remote), Some(task)) => {
            let base = row.base.as_ref().context("task baseline")?.fields();
            let mut body = task.fields();
            body.as_object_mut().unwrap().retain(|k, v| base[k] != *v);
            ("PATCH", item_url(collection.as_str(), remote)?, body)
        }
        (Some(remote), None) => (
            "DELETE",
            item_url(collection.as_str(), remote)?,
            Value::Null,
        ),
        (None, Some(task)) => {
            let mut body = task.fields();
            body["linkedResources"] = json!([{"applicationName":APP,"displayName":APP,"externalId":format!("robotou-{}",row.nonce)}]);
            ("POST", collection.clone(), body)
        }
        _ => return Ok(false),
    };
    if let Some(previous) = &row.sent {
        let Some(ui) = ui else { return Ok(false) };
        let current = row.local.as_ref().context("missing task")?;
        let warning = tr("The previous upload could not be confirmed. Check Microsoft To Do first. Retry the current version? This may create a duplicate.");
        if !ui.ask(format!(
            "{}: {}\nrobotou: {}\n{warning}",
            tr("Previous attempt"),
            previous.fields(),
            current.fields()
        ))? {
            return Ok(false);
        }
    } else if (ui.is_some() || method == "DELETE")
        && !proposal(
            ui,
            if method == "DELETE" {
                "Delete this Microsoft task?"
            } else {
                "Upload this task to Microsoft?"
            },
            row.local.as_ref(),
            row.base.as_ref(),
        )?
    {
        return Ok(false);
    }
    let tx = db.unchecked_transaction()?;
    ensure!(link(&tx, row.id)? == *row, "task changed during approval");
    if method == "POST" {
        changed(tx.execute(
            "UPDATE todo_link SET sent=? WHERE local=? AND remote IS NULL",
            params![serde_json::to_string(&row.local)?, row.id],
        )?)?;
    } else {
        validate_etag(row.tag.as_deref().context("missing task version")?)?;
    }
    tx.commit()?;
    let result = transport(request(method, url, row.tag.clone(), body));
    // Roll back only this attempt's freeze. An older uncertain attempt must
    // still require review even if its manual retry was definitely rejected.
    if method == "POST"
        && match &result {
            Ok((status, _)) => rejected(*status),
            Err(error) => error.is::<NotSent>(),
        }
    {
        changed(db.execute(
            "UPDATE todo_link SET sent=? WHERE local=? AND nonce=? AND remote IS NULL AND sent=?",
            params![
                row.sent.as_ref().map(serde_json::to_string).transpose()?,
                row.id,
                row.nonce,
                serde_json::to_string(&row.local)?
            ],
        )?)?;
    }
    let (status, receipt) = result?;
    if status == 412 {
        return Ok(false);
    }
    if method == "DELETE" {
        ensure!(status == 204, "delete not confirmed");
        forget(db, row.id)?;
        return Ok(true);
    }
    ensure!(
        status == if method == "POST" { 201 } else { 200 },
        "task write failed"
    );
    let remote = required(&receipt, "id")?;
    let (tag, cloud) = verified(&receipt)?;
    ensure!(
        row.remote
            .as_deref()
            .is_none_or(|expected| expected == remote)
            && row.local.as_ref() == Some(&cloud),
        "wrong task receipt"
    );
    ack(db, row.id, remote, tag, &cloud)?;
    Ok(true)
}
