//! Microsoft To Do. Each bound list has a separate cursor, queue and
//! link namespace. Missing objects require an independent item lookup.
//! Never automatically replay an ambiguous create: first look for its nonce
//! across the entire list, then allow a separately reviewed manual retry.
use super::*;
use std::collections::BTreeMap;
mod feed;
mod lists;
mod reminders;
mod steps;
pub(super) use lists::{bind_list, choose, discover, sync_bound, Directory};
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

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Clone)]
struct Task {
    title: String,
    due: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clock: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reminder: Option<i64>,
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
        if self.clock.is_some() {
            let t = self.deadline().context("invalid local time")?;
            ensure!(
                t.time() != chrono::NaiveTime::MIN && (1..=9999).contains(&t.year()),
                "ambiguous midnight deadline"
            );
        }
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
                && item["body"]["contentType"] == "text",
            "unsupported task"
        );
        let mut task = Self {
            title: required(item, "title")?.into(),
            due: None,
            clock: None,
            reminder: None,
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
        task.decode_schedule(item)?;
        task.validate()?;
        Ok(task)
    }
    fn fields(&self) -> Value {
        json!({"title":self.title,"body":{"contentType":"text","content":self.note},
            "dueDateTime":self.deadline().map(reminders::wire),
            "isReminderOn":self.reminder.is_some(),
            "reminderDateTime":self.reminder.and_then(|t|DateTime::from_timestamp(t,0)).map(reminders::wire),
            "importance":match self.priority{1=>"high",3=>"low",_=>"normal"},
            "status":if self.done{"completed"}else{"notStarted"}})
    }
    fn store(&self, db: &Connection, local: Option<i64>, bucket: &str) -> Result<i64> {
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
        db.execute("INSERT INTO task_info(task_id,note,list_name) VALUES(?,?,?) ON CONFLICT(task_id) DO UPDATE SET note=excluded.note",params![id,self.note,bucket])?;
        self.store_schedule(db, id)?;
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
    bucket: String,
    children: bool,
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
    let (bucket,allowed,children):(String,bool,bool)=db.query_row(
        "SELECT coalesce(l.bucket,i.list_name,''), b.enabled IS 1 AND (l.remote IS NOT NULL OR l.sent IS NOT NULL OR l.local>b.cutoff),
        EXISTS(SELECT 1 FROM task_info WHERE parent_id=l.local) OR EXISTS(SELECT 1 FROM todo_steps WHERE parent=l.local)
        FROM todo_link l LEFT JOIN task_info i ON i.task_id=l.local
        LEFT JOIN todo_lists b ON b.name=coalesce(l.bucket,i.list_name,'') WHERE l.local=?",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    let mut row=db.query_row("SELECT t.title,t.due,t.priority,t.done,coalesce(i.note,''),
        i.parent_id IS NOT NULL OR coalesce(i.list_name,'')<>?2 OR EXISTS(SELECT 1 FROM task_timing WHERE task_id=t.id AND
        (rule<>'once' OR snooze IS NOT NULL))
        FROM tasks t LEFT JOIN task_info i ON i.task_id=t.id WHERE t.id=?1",params![id,bucket],|r|Ok((Task{
            title:r.get(0)?,due:r.get(1)?,priority:r.get(2)?,done:r.get(3)?,note:r.get(4)?,clock:None,reminder:None
        },r.get::<_,bool>(5)?))).optional()?;
    let mut protected = !allowed;
    if let Some((task, private)) = &mut row {
        protected |= *private || task.read_schedule(db, id).is_err() || task.validate().is_err();
    }
    Ok(Link {
        id,
        remote,
        base: base.as_deref().map(serde_json::from_str).transpose()?,
        tag,
        nonce,
        sent: sent.as_deref().map(serde_json::from_str).transpose()?,
        local: row.map(|r| r.0),
        bucket,
        children,
        protected,
    })
}
fn ack(db: &Connection, id: i64, remote: &str, tag: &str, task: &Task, bucket: &str) -> Result<()> {
    changed(db.execute(
        "UPDATE todo_link SET remote=?,tag=?,base=?,sent=NULL,bucket=? WHERE local=?",
        params![remote, tag, serde_json::to_string(task)?, bucket, id],
    )?)
}

fn forget(db: &Connection, id: i64) -> Result<()> {
    changed(db.execute("DELETE FROM todo_link WHERE local=?", [id])?)
}
fn proposal(
    ui: Option<&dyn Dialog>,
    bucket: &str,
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
        "[{bucket}] robotou: {}\nMicrosoft To Do: {}\n{}",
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
        Ok(!row.protected && !row.children && row.local==row.base && db.query_row(
            "SELECT tags='' AND NOT EXISTS(SELECT 1 FROM task_timing WHERE task_id=tasks.id) FROM tasks WHERE id=?",
            [id],|r|r.get::<_,bool>(0))?)
    };
    let remove = pristine(db)? && proposal(ui,&row.bucket,
        "Task no longer in this list. Remove the unchanged local copy and retain a recovery snapshot?",
        row.local.as_ref(),None)?;
    if !remove
        && !proposal(
            ui,
            &row.bucket,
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
        &row.bucket,
        "Keep the local version private and track the Microsoft task separately?",
        row.local.as_ref(),
        Some(cloud),
    )? {
        return Ok(false);
    }
    let tx = db.unchecked_transaction()?;
    ensure!(link(&tx, row.id)? == *row, "stale proposal");
    forget(&tx, row.id)?;
    let new = cloud.store(&tx, None, &row.bucket)?;
    ack(&tx, new, remote, tag, cloud, &row.bucket)?;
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
    let url = feed::expand(feed::collection(list)?);
    let mut items = BTreeMap::new();
    for item in pages(transport, url)? {
        let id = required(&item, "id")?.to_owned();
        ensure!(items.insert(id, item).is_none(), "duplicate task");
    }
    reconcile(
        db,
        list,
        transport,
        upload,
        ui,
        feed::Batch {
            items,
            full: true,
            queued: HashSet::new(),
        },
    )
}

fn reconcile(
    db: &Connection,
    list: &str,
    transport: &mut Transport<'_>,
    upload: bool,
    ui: Option<&dyn Dialog>,
    batch: feed::Batch,
) -> Result<bool> {
    let feed::Batch {
        mut items,
        full,
        queued,
    } = batch;
    let collection = feed::collection(list)?;
    let bucket = lists::name(db, list)?;
    let step_ui = ui.filter(|_| upload);
    let mut markers = BTreeMap::new();
    let mut duplicates = HashSet::new();
    for (id, item) in &items {
        if let Some(nonce) = marker(item) {
            let other:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM todo_link WHERE nonce=? AND (remote IS NOT NULL OR sent IS NOT NULL) AND (remote<>? OR bucket<>?))",params![nonce,id,bucket],|r|r.get(0))?;
            if markers.insert(nonce.to_owned(), id.clone()).is_some() || other {
                duplicates.insert(nonce.to_owned());
            }
        }
    }
    let ids = db
        .prepare(
            "SELECT l.local FROM todo_link l LEFT JOIN task_info i ON i.task_id=l.local
            WHERE coalesce(l.bucket,i.list_name,'')=? AND i.parent_id IS NULL ORDER BY l.local",
        )?
        .query_map([&bucket], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // A delayed original may appear alongside a user-approved retry. Do not
    // guess which one to track or let that pair stall the rest of the list.
    let mut pending = !duplicates.is_empty();
    for id in ids {
        let mut row = link(db, id)?;
        ensure!(row.bucket == bucket, "task list changed");
        if duplicates.contains(&row.nonce) {
            continue;
        }
        if let Some(sent) = &row.sent {
            let Some(remote) = markers.get(&row.nonce) else {
                pending |= !upload
                    || ui.is_none()
                    || row.protected
                    || row.local.is_none()
                    || !send(db, &row, &collection, transport, ui, false)?;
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
            ack(db, id, remote, tag, &cloud, &bucket)?;
            row = link(db, id)?;
        }
        let Some(remote) = row.remote.as_deref() else {
            if row.local.is_none() {
                forget(db, id)?;
            } else {
                pending |= row.protected
                    || !upload
                    || !send(db, &row, &collection, transport, ui, false)?
                    || row.children;
            }
            continue;
        };
        let item = if let Some(item) = items.remove(remote) {
            item
        } else {
            if !full
                && !queued.contains(remote)
                && row.local == row.base
                && !row.children
                && !row.protected
            {
                continue;
            }
            let Some(item) = feed::fetch(&collection, remote, transport)? else {
                if review_removal(db, &row, ui)? {
                    feed::done(db, list, remote)?;
                } else {
                    pending = true;
                }
                continue;
            };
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
                cloud.store(&tx, Some(id), &bucket)?;
            }
            ack(&tx, id, remote, tag, &cloud, &bucket)?;
            tx.commit()?;
            if steps::sync(db, id, &item, &collection, transport, step_ui)? {
                pending = true;
            } else {
                feed::done(db, list, remote)?;
            }
        } else if cloud == *base && row.tag.as_deref() == Some(tag) {
            if !upload
                || !send(db, &row, &collection, transport, ui, false)?
                || (row.local.is_some()
                    && steps::sync(db, id, &item, &collection, transport, step_ui)?)
            {
                pending = true;
            } else {
                feed::done(db, list, remote)?;
            }
        } else if review_conflict(db, &row, remote, tag, &cloud, ui)? {
            db.execute(
                "INSERT OR IGNORE INTO todo_queue VALUES(?,?)",
                params![list, remote],
            )?;
        } else {
            pending = true;
        }
    }
    for (remote, item) in items {
        if marker(&item).is_some_and(|nonce| duplicates.contains(nonce)) {
            continue;
        }
        if let Ok((tag, cloud)) = verified(&item) {
            let tx = db.unchecked_transaction()?;
            let id = cloud.store(&tx, None, &bucket)?;
            ack(&tx, id, &remote, tag, &cloud, &bucket)?;
            tx.commit()?;
            if steps::sync(db, id, &item, &collection, transport, step_ui)? {
                pending = true;
            } else {
                feed::done(db, list, &remote)?;
            }
        } else {
            pending = true
        }
    }
    Ok(pending)
}

// Share the scheduler's eligibility rules without reading titles, notes or payloads.
// A paused list may still contain a create awaiting its first acknowledgement.
const TASK_STATUS: &str = "SELECT l.local IS NULL OR b.enabled IS NOT 1
        OR (l.remote IS NULL AND l.sent IS NULL AND l.local<=b.cutoff) AS local_only,
        l.sent IS NOT NULL, l.remote IS NOT NULL
     FROM tasks t LEFT JOIN task_info i ON i.task_id=t.id
     LEFT JOIN todo_link l ON l.local=t.id
     LEFT JOIN todo_lists b ON b.name=coalesce(l.bucket,i.list_name,'')
     WHERE i.parent_id IS NULL";

pub(super) fn local_tasks(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        &format!("SELECT count(*) FROM ({TASK_STATUS}) WHERE local_only"),
        [],
        |r| r.get(0),
    )?)
}

pub(super) fn counts(db: &Connection, cancelled: impl Fn() -> bool) -> Result<[usize; 4]> {
    let mut counts = [0; 4];
    let mut query = db.prepare(TASK_STATUS)?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(!cancelled(), "task summary closed");
        let index = if row.get(1)? {
            1 // Unconfirmed takes precedence even when the list is now paused.
        } else if row.get(0)? {
            2 // Local or paused
        } else if row.get(2)? {
            3 // Linked, possibly with local edits
        } else {
            0 // Not uploaded
        };
        counts[index] += 1;
    }
    Ok(counts)
}

// Never infer a cloud list from the local label. Only the explicitly
// confirmed default list can receive previously private, ungrouped tasks.
pub(super) fn offer_tasks(
    db: &Connection,
    default: &str,
    transport: &mut Transport<'_>,
    ui: &dyn Dialog,
) -> Result<bool> {
    let ids = db
        .prepare(
            "SELECT t.id FROM tasks t LEFT JOIN task_info i ON i.task_id=t.id
        WHERE i.parent_id IS NULL AND coalesce(i.list_name,'')=''
        AND NOT EXISTS(SELECT 1 FROM todo_link WHERE local=t.id) ORDER BY t.id",
        )?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if ids.is_empty()
        || !ui.ask(format!(
            "{} ({})",
            tr("Review local-only tasks for upload to the default Microsoft To Do list?"),
            ids.len()
        ))?
    {
        return Ok(false);
    }
    let collection = feed::collection(default)?;
    let mut pending = false;
    for id in ids {
        // Preview with the normal task validation rules. No transaction or
        // durable link survives while the user is deciding.
        let tx = db.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO todo_link(local,nonce) VALUES(?,lower(hex(randomblob(16))))",
            [id],
        )?;
        let row = link(&tx, id)?;
        tx.rollback()?;
        if row.local.is_some() && !row.protected && row.bucket.is_empty() && !row.children {
            pending |= !send(db, &row, &collection, transport, Some(ui), true)?;
        }
    }
    Ok(pending)
}

fn send(
    db: &Connection,
    row: &Link,
    collection: &Url,
    transport: &mut Transport<'_>,
    ui: Option<&dyn Dialog>,
    enroll: bool,
) -> Result<bool> {
    if ui.is_none()
        && row.remote.is_none()
        && (!row.bucket.is_empty()
            || row.children
            || row
                .local
                .as_ref()
                .is_some_and(|t| t.clock.is_some() || t.reminder.is_some()))
    {
        return Ok(false);
    }
    let (method, url, body) = match (&row.remote, &row.local) {
        (Some(remote), Some(task)) => {
            let base = row.base.as_ref().context("task baseline")?.fields();
            let mut body = task.fields();
            body.as_object_mut().unwrap().retain(|k, v| base[k] != *v);
            // A grant issued by an earlier version did not cover uploading
            // alarms or timed deadlines. Review such changes explicitly.
            if ui.is_none()
                && (body.get("isReminderOn").is_some()
                    || body.get("reminderDateTime").is_some()
                    || (body.get("dueDateTime").is_some()
                        && (task.clock.is_some()
                            || row.base.as_ref().is_some_and(|t| t.clock.is_some()))))
            {
                return Ok(false);
            }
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
            "[{}] {}: {}\nrobotou: {}\n{warning}",
            row.bucket,
            tr("Previous attempt"),
            previous.fields(),
            current.fields()
        ))? {
            return Ok(false);
        }
    } else if (ui.is_some() || method == "DELETE")
        && !proposal(
            ui,
            &row.bucket,
            if enroll {
                "Create this task in Microsoft To Do and link future edits? Check for duplicates first. Saved sync settings will apply."
            } else if method == "DELETE" {
                "Delete this Microsoft task?"
            } else {
                "Upload this task to Microsoft?"
            },
            row.local.as_ref(),
            row.base.as_ref(),
        )?
    {
        // Declining a private item leaves it outside the outbox.
        return Ok(enroll);
    }
    let tx = db.unchecked_transaction()?;
    if enroll {
        ensure!(
            method == "POST"
                && ui.is_some_and(|ui| ui.active())
                && row.bucket.is_empty()
                && !row.protected
                && !row.children,
            "invalid task enrollment"
        );
        tx.execute(
            "INSERT INTO todo_link(local,nonce) VALUES(?,?)",
            params![row.id, row.nonce],
        )?;
    }
    ensure!(link(&tx, row.id)? == *row, "task changed during approval");
    if method == "POST" {
        changed(tx.execute(
            "UPDATE todo_link SET sent=?,bucket=? WHERE local=? AND remote IS NULL",
            params![serde_json::to_string(&row.local)?, row.bucket, row.id],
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
            "UPDATE todo_link SET sent=?1,bucket=CASE WHEN ?1 IS NOT NULL THEN bucket END WHERE local=?2 AND nonce=?3 AND remote IS NULL AND sent=?4",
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
    ack(db, row.id, remote, tag, &cloud, &row.bucket)?;
    Ok(true)
}
