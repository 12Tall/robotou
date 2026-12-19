//! Checklist items have no linked-resource nonce. Freeze before POST and
//! never infer success from a title alone. Do not mutate an existing item
//! without a version, including when Graph omits ETags on this resource.
use super::*;

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct Step {
    title: String,
    done: bool,
}

impl Step {
    fn decode(v: &Value) -> Result<Self> {
        let title = required(v, "displayName")?;
        ensure!(
            title == title.trim() && title.len() <= 2048 && !title.contains('|'),
            "unsupported step"
        );
        Ok(Self {
            title: title.into(),
            done: v["isChecked"].as_bool().context("invalid step")?,
        })
    }
    fn fields(&self) -> Value {
        json!({"displayName":self.title,"isChecked":self.done})
    }
}

fn local(db: &Connection, parent: i64, id: i64) -> Result<Option<Step>> {
    Ok(db
        .query_row(
            "SELECT title,done FROM tasks JOIN task_info ON task_id=id WHERE parent_id=? AND id=?",
            params![parent, id],
            |r| {
                Ok(Step {
                    title: r.get(0)?,
                    done: r.get(1)?,
                })
            },
        )
        .optional()?)
}

fn record(db: &Connection, parent: i64, id: i64, item: &Value, step: &Step) -> Result<()> {
    let remote = required(item, "id")?;
    let tag = item["@odata.etag"].as_str();
    if let Some(tag) = tag {
        validate_etag(tag)?;
    }
    db.execute("INSERT INTO todo_steps(local,parent,remote,base,tag) VALUES(?,?,?,?,?)
        ON CONFLICT(local) DO UPDATE SET remote=excluded.remote,base=excluded.base,tag=excluded.tag",
        params![id,parent,remote,serde_json::to_string(step)?,tag])?;
    db.execute(
        "DELETE FROM todo_link WHERE local=? AND remote IS NULL AND sent IS NULL",
        [id],
    )?;
    Ok(())
}

fn approve(ui: Option<&dyn Dialog>, parent: &str, step: &Step, question: &str) -> Result<bool> {
    let Some(ui) = ui else { return Ok(false) };
    ui.ask(format!(
        "Microsoft To Do: {parent}\n{}\n{}",
        step.fields(),
        tr(question)
    ))
}

pub(super) fn sync(
    db: &Connection,
    parent: i64,
    item: &Value,
    collection: &Url,
    transport: &mut Transport<'_>,
    ui: Option<&dyn Dialog>,
) -> Result<bool> {
    let binding = link(db, parent)?;
    ensure!(
        !binding.protected && binding.remote.as_deref() == Some(required(item, "id")?),
        "task list changed"
    );
    let description = format!("[{}] {}", binding.bucket, required(item, "title")?);
    let title = description.as_str();
    let mut url = item_url(collection.as_str(), required(item, "id")?)?;
    url.path_segments_mut().unwrap().push("checklistItems");
    let children = binding.children;
    let steps = match item["checklistItems"].as_array() {
        Some(v) if item.get("checklistItems@odata.nextLink").is_none() => v.clone(),
        None if !children && item.get("checklistItems@odata.nextLink").is_none() => {
            return Ok(false)
        }
        _ => pages(transport, url.clone())?,
    };
    let mut remote = BTreeMap::new();
    for v in steps {
        let id = required(&v, "id")?.to_owned();
        ensure!(remote.insert(id, v).is_none(), "duplicate checklist item");
    }
    let rows = db
        .prepare("SELECT local,remote,base,tag FROM todo_steps WHERE parent=? ORDER BY local")?
        .query_map([parent], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let tracked: HashSet<_> = rows.iter().filter_map(|(_, id, _, _)| id.clone()).collect();
    let mut pending = false;
    for (id, key, base, tag) in rows {
        let base: Step = serde_json::from_str(&base)?;
        let ours = local(db, parent, id)?;
        let Some(key) = key else {
            // Only an explicit review can associate a lost POST with an
            // otherwise untracked matching step. Never issue a second POST.
            let matches: Vec<_> = remote
                .iter()
                .filter(|(k, v)| !tracked.contains(*k) && Step::decode(v).is_ok_and(|s| s == base))
                .map(|(k, _)| k.clone())
                .collect();
            if matches.len() == 1
                && approve(
                    ui,
                    title,
                    &base,
                    "Link this matching checklist item to the unconfirmed upload?",
                )?
            {
                let tx = db.unchecked_transaction()?;
                ensure!(local(&tx, parent, id)? == ours, "checklist changed");
                record(&tx, parent, id, &remote[&matches[0]], &base)?;
                tx.commit()?;
            } else {
                pending = true;
            }
            for k in matches {
                remote.remove(&k);
            }
            continue;
        };
        let Some(v) = remote.remove(&key) else {
            // Absence from an expansion alone cannot delete a local step.
            let (status, reply) = transport(request(
                "GET",
                item_url(url.as_str(), &key)?,
                None,
                Value::Null,
            ))?;
            if status == 404
                && reply["error"]["code"] == "ErrorItemNotFound"
                && (ours.is_none()
                    || approve(
                        ui,
                        title,
                        &base,
                        "Cloud checklist item removed. Keep the local copy private?",
                    )?)
            {
                let tx = db.unchecked_transaction()?;
                ensure!(local(&tx, parent, id)? == ours, "checklist changed");
                tx.execute("DELETE FROM todo_steps WHERE local=?", [id])?;
                tx.commit()?;
            } else {
                pending = true;
            }
            continue;
        };
        let Ok(cloud) = Step::decode(&v) else {
            pending = true;
            continue;
        };
        if ours.as_ref() == Some(&base) || ours.as_ref() == Some(&cloud) {
            let tx = db.unchecked_transaction()?;
            ensure!(local(&tx, parent, id)? == ours, "checklist changed");
            if ours.as_ref() != Some(&cloud) {
                changed(tx.execute(
                    "UPDATE tasks SET title=?,done=?,revision=revision+1 WHERE id=?",
                    params![cloud.title, cloud.done, id],
                )?)?;
            }
            record(&tx, parent, id, &v, &cloud)?;
            tx.commit()?;
            continue;
        }
        let Some(tag) = tag.filter(|t| v["@odata.etag"] == *t && cloud == base) else {
            pending = true;
            continue;
        };
        validate_etag(&tag)?;
        let (method, body, question) = match &ours {
            Some(step) => (
                "PATCH",
                step.fields(),
                "Update this Microsoft checklist item?",
            ),
            None => (
                "DELETE",
                Value::Null,
                "Delete this Microsoft checklist item?",
            ),
        };
        if !approve(ui, title, ours.as_ref().unwrap_or(&base), question)? {
            pending = true;
            continue;
        }
        ensure!(
            local(db, parent, id)? == ours && link(db, parent)? == binding,
            "checklist changed"
        );
        let (status, receipt) = transport(request(
            method,
            item_url(url.as_str(), &key)?,
            Some(tag),
            body,
        ))?;
        if status == 412 {
            pending = true;
            continue;
        }
        if let Some(step) = ours {
            ensure!(
                status == 200 && receipt["id"] == key && Step::decode(&receipt)? == step,
                "unverified checklist change"
            );
            record(db, parent, id, &receipt, &step)?;
        } else {
            ensure!(status == 204, "unverified checklist deletion");
            db.execute("DELETE FROM todo_steps WHERE local=?", [id])?;
        }
    }
    let candidates=db.prepare("SELECT task_id FROM task_info JOIN todo_link ON local=task_id WHERE parent_id=? AND sent IS NULL AND remote IS NULL AND NOT EXISTS(SELECT 1 FROM todo_steps WHERE local=task_id)")?
        .query_map([parent],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for id in candidates {
        let Some(step) = local(db, parent, id)? else {
            continue;
        };
        if !approve(
            ui,
            title,
            &step,
            "Create this Microsoft checklist item? Only title and completion sync.",
        )? {
            pending = true;
            continue;
        }
        let tx = db.unchecked_transaction()?;
        ensure!(
            local(&tx, parent, id)?.as_ref() == Some(&step) && link(&tx, parent)? == binding,
            "checklist changed"
        );
        tx.execute(
            "INSERT INTO todo_steps(local,parent,base) VALUES(?,?,?)",
            params![id, parent, serde_json::to_string(&step)?],
        )?;
        forget(&tx, id)?;
        tx.commit()?;
        let result = transport(request("POST", url.clone(), None, step.fields()));
        if matches!(&result,Err(e) if e.is::<NotSent>())
            || matches!(&result,Ok((s,_)) if rejected(*s))
        {
            let tx = db.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM todo_steps WHERE local=? AND remote IS NULL",
                [id],
            )?;
            tx.execute(
                "INSERT INTO todo_link(local,nonce) VALUES(?,lower(hex(randomblob(16))))",
                [id],
            )?;
            tx.commit()?;
        }
        let (status, receipt) = result?;
        ensure!(
            status == 201 && Step::decode(&receipt)? == step,
            "unverified checklist creation"
        );
        record(db, parent, id, &receipt, &step)?;
    }
    if remote.is_empty() {
        return Ok(pending);
    }
    let tx = db.unchecked_transaction()?;
    ensure!(link(&tx, parent)?.local == binding.local, "parent changed");
    for (_, v) in remote {
        let Ok(step) = Step::decode(&v) else {
            pending = true;
            continue;
        };
        tx.execute(
            "INSERT INTO tasks(title,done,priority,tags) VALUES(?,?,2,'')",
            params![step.title, step.done],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO task_info(task_id,parent_id) VALUES(?,?)",
            params![id, parent],
        )?;
        record(&tx, parent, id, &v, &step)?;
    }
    tx.commit()?;
    Ok(pending)
}
