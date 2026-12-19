//! A delta is not a snapshot. Commit its cursor together with a durable set
//! of IDs to reconcile. Failed/partial pulls never advance the cursor; failed
//! applications are retried by ID, not by replaying a stale response body.
use super::*;

pub(super) fn collection(id: &str) -> Result<Url> {
    let mut url = item_url(LISTS, id)?;
    url.path_segments_mut().unwrap().push("tasks");
    Ok(url)
}

pub(super) fn expand(mut url: Url) -> Url {
    url.query_pairs_mut()
        .append_pair("$expand", "linkedResources,checklistItems");
    url
}

fn trusted(base: &Url, raw: &str) -> Result<Url> {
    ensure!(!raw.chars().any(char::is_control), "invalid task cursor");
    let url = Url::parse(raw)?;
    ensure!(
        url.origin() == base.origin()
            && url.path() == base.path()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.query().is_some_and(|q| !q.is_empty()),
        "untrusted task cursor"
    );
    Ok(url)
}

pub(super) struct Batch {
    pub items: BTreeMap<String, Value>,
    pub full: bool,
    pub queued: HashSet<String>,
}

fn queued(db: &Connection, list: &str) -> Result<HashSet<String>> {
    let mut stmt = db.prepare("SELECT remote FROM todo_queue WHERE list=?")?;
    let rows = stmt.query_map([list], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn done(db: &Connection, list: &str, remote: &str) -> Result<()> {
    db.execute(
        "DELETE FROM todo_queue WHERE list=? AND remote=?",
        params![list, remote],
    )?;
    Ok(())
}

fn delta(db: &Connection, list: &str, transport: &mut Transport<'_>) -> Result<Option<Batch>> {
    let mut base = collection(list)?;
    base.path_segments_mut().unwrap().push("delta");
    let saved: Option<String> =
        db.query_row("SELECT cursor FROM todo_lists WHERE id=?", [list], |r| {
            r.get(0)
        })?;
    let mut full = saved.is_none();
    let mut url = match &saved {
        Some(raw) => trusted(&base, raw)?,
        None => expand(base.clone()),
    };
    let mut visited = HashSet::new();
    let mut items = BTreeMap::new();
    let mut seen = HashSet::new();
    let cursor = loop {
        ensure!(
            visited.len() < 1000 && visited.insert(url.clone()),
            "task delta loop"
        );
        let (status, mut page) = transport(request("GET", url, None, Value::Null))?;
        if status == 410 && !full {
            // Ignore Location: construct the reset from the verified list ID.
            full = true;
            items.clear();
            seen.clear();
            url = expand(base.clone());
            continue;
        }
        if matches!(status, 405 | 501)
            || (status == 400 && page["error"]["code"] == "Request_UnsupportedQuery")
        {
            return Ok(None);
        }
        ensure!(status == 200, "task delta unavailable");
        let Value::Array(values) = page["value"].take() else {
            anyhow::bail!("missing task delta")
        };
        for item in values {
            let id = required(&item, "id")?.to_owned();
            ensure!(seen.len() < 20000, "task delta too large");
            // Repeated IDs, tombstones and partial projections require a
            // current lookup. Never infer deletion from absence or ordering.
            if !seen.insert(id.clone())
                || item.get("@removed").is_some()
                || verified(&item).is_err()
            {
                items.remove(&id);
            } else {
                items.insert(id, item);
            }
        }
        match (page.get("@odata.nextLink"), page.get("@odata.deltaLink")) {
            (Some(_), None) => url = trusted(&base, required(&page, "@odata.nextLink")?)?,
            (None, Some(_)) => break trusted(&base, required(&page, "@odata.deltaLink")?)?,
            _ => anyhow::bail!("incomplete task delta"),
        }
    };
    let tx = db.unchecked_transaction()?;
    changed(tx.execute(
        "UPDATE todo_lists SET cursor=? WHERE id=? AND cursor IS ? AND enabled",
        params![cursor.as_str(), list, saved],
    )?)?;
    if full {
        tx.execute("INSERT OR IGNORE INTO todo_queue SELECT ?1,remote FROM todo_link WHERE remote IS NOT NULL AND bucket=(SELECT name FROM todo_lists WHERE id=?1)",[list])?;
    }
    {
        let mut stmt = tx.prepare("INSERT OR IGNORE INTO todo_queue VALUES(?,?)")?;
        for id in seen {
            stmt.execute(params![list, id])?;
        }
    }
    tx.commit()?;
    let queued = queued(db, list)?;
    Ok(Some(Batch {
        items,
        full,
        queued,
    }))
}

pub(super) fn fetch(
    collection: &Url,
    id: &str,
    transport: &mut Transport<'_>,
) -> Result<Option<Value>> {
    let url = expand(item_url(collection.as_str(), id)?);
    let (status, item) = transport(request("GET", url, None, Value::Null))?;
    if status == 404 && item["error"]["code"] == "ErrorItemNotFound" {
        return Ok(None);
    }
    ensure!(
        status == 200 && required(&item, "id")? == id,
        "unverified task"
    );
    Ok(Some(item))
}

pub(super) fn sync(
    db: &Connection,
    list: &str,
    transport: &mut Transport<'_>,
    upload: bool,
    ui: Option<&dyn Dialog>,
) -> Result<bool> {
    let bucket = lists::name(db, list)?;
    let uncertain: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM todo_link WHERE bucket=? AND sent IS NOT NULL)",
        [&bucket],
        |r| r.get(0),
    )?;
    if !uncertain {
        if let Some(mut batch) = delta(db, list, transport)? {
            let collection = collection(list)?;
            for remote in &batch.queued {
                if batch.items.contains_key(remote) {
                    continue;
                }
                let known: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM todo_link WHERE bucket=? AND remote=?)",
                    params![bucket, remote],
                    |r| r.get(0),
                )?;
                if !known {
                    if let Some(item) = fetch(&collection, remote, transport)? {
                        batch.items.insert(remote.clone(), item);
                    } else {
                        done(db, list, remote)?;
                    }
                }
            }
            return reconcile(db, list, transport, upload, ui, batch);
        }
    }
    // A nonce search must inspect every page, even on an empty delta.
    run(db, list, transport, upload, ui)
}
