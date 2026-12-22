//! Personal tools stay on the client. Only the title projection can run
//! automatically. A fresh preview binds all other operations to one target.
use crate::{
    app::App,
    calendar::{self, destination::Overview, Calendar},
    memo,
    personal::{self, Board, Key},
    todo::Tasks,
};
use anyhow::{ensure, Context, Result};
use robotou_core::{i18n::tr, pane::AgentFileReview as Review, t, Ctx};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

const STALE: &str = "Item changed or unavailable. Review again.";
const MAIL: &str = "Open and unlock Mail first.";
const DOC: &str = "Share this body with the current model?";
const INVALID: &str = "Invalid personal tool input";

enum Response {
    Card(Vec<String>, Review),
    Answer(String),
}

fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().context(tr(INVALID))
}
fn id(v: &Value) -> Result<Option<i64>> {
    v.get("id")
        .map(|n| n.as_i64().filter(|id| *id > 0).context(tr(INVALID)))
        .transpose()
}
fn module<'a>(name: &str, v: &'a Value) -> Result<&'a str> {
    Ok(match name {
        "calendar_save" => "calendar",
        "memo_save" => "memo",
        "todo_save" | "todo_complete" => "todo",
        "mail_send" => "mail",
        "personal_list" | "personal_read" => field(v, "module")?,
        _ => anyhow::bail!("{}", tr(INVALID)),
    })
}

// Include the resolved identity, not just what the provider supplied. The
// comparison is repeated inside the transaction used for the actual write.
fn gate(
    name: &str,
    v: &Value,
    identity: &Value,
    lines: Vec<String>,
    approved: Option<&Review>,
) -> Result<Option<Response>> {
    let bytes = serde_json::to_vec(&(name, v, identity, &lines))?;
    let stamp = Review::Personal(Sha256::digest(bytes).into());
    if let Some(given) = approved {
        ensure!(given == &stamp, "{}", tr(STALE));
        Ok(None)
    } else {
        Ok(Some(Response::Card(lines, stamp)))
    }
}

fn list(db: &Connection, module: &str, query: &str) -> Result<Response> {
    let sql=match module {
        "memo"=>"SELECT id,title,datetime(updated,'unixepoch','localtime') FROM memos WHERE instr(lower(title),lower(?1)) ORDER BY updated DESC,id DESC LIMIT 50",
        "todo"=>"SELECT id,title,due FROM tasks WHERE instr(lower(title),lower(?1)) ORDER BY done, due IS NULL,due,id DESC LIMIT 50",
        "calendar"=>"SELECT id,title,date FROM (SELECT id,trim(substr(spec,1,instr(spec,'|')-1)) date,
          trim(substr(rest,1,instr(rest||'|','|')-1)) title FROM (SELECT id,spec,substr(spec,instr(spec,'|')+1) rest FROM events))
          WHERE instr(lower(title),lower(?1)) ORDER BY date < date('now','localtime'),date LIMIT 50",
        _=>anyhow::bail!("{}",tr(INVALID)),
    };
    let rows=db.prepare(sql)?.query_map([query],|r|Ok(json!({
        "id":r.get::<_,i64>(0)?,"title":r.get::<_,String>(1)?,"date":r.get::<_,Option<String>>(2)?
    })))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Response::Answer(serde_json::to_string(&rows)?))
}

fn local(root: &Path, name: &str, v: &Value, approved: Option<&Review>) -> Result<Response> {
    let module = module(name, v)?;
    let (schema, caption) = match module {
        "calendar" => (Calendar::SCHEMA, "Calendar"),
        "todo" => (Tasks::SCHEMA, "Todo"),
        "memo" => (memo::SCHEMA, "Memos"),
        _ => anyhow::bail!("{}", tr(INVALID)),
    };
    let file = root.join("local.sqlite3");
    let db = if approved.is_some() && name != "personal_read" {
        personal::open(root, schema)?
    } else if file.try_exists()? {
        let db = Connection::open_with_flags(
            &file,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(std::time::Duration::from_millis(100))?;
        db.execute_batch("PRAGMA trusted_schema=OFF")?;
        db
    } else {
        // A preview must not create files, run migrations or install triggers.
        let db = Connection::open_in_memory()?;
        db.execute_batch(schema)?;
        db
    };
    if name == "personal_list" {
        return list(&db, module, v["query"].as_str().unwrap_or_default());
    }
    let tx = db.unchecked_transaction()?;
    let old = if let Some(id) = id(v)? {
        let sql = match module {
            "calendar" => "SELECT revision,spec FROM events WHERE id=?",
            "todo" => "SELECT revision,title FROM tasks WHERE id=?",
            _ => "SELECT revision,title FROM memos WHERE id=?",
        };
        Some(
            tx.query_row(sql, [id], |r| {
                Ok((Key(id, r.get(0)?), r.get::<_, String>(1)?))
            })
            .context(tr(STALE))?,
        )
    } else {
        None
    };
    let key = old.as_ref().map(|o| o.0);
    let identity = json!([root, key.map(|Key(i, r)| [i, r])]);
    let mut lines = vec![format!(
        "{}  ·  {}",
        tr(caption),
        old.as_ref()
            .map_or_else(|| t!("New"), |(key, title)| format!("#{}   {title}", key.0))
    )];
    macro_rules! review {
        () => {
            if let Some(card) = gate(name, v, &identity, lines, approved)? {
                return Ok(card);
            }
        };
    }
    let mut result = json!({"saved":true});
    match name {
        "personal_read" => {
            let Key(id, _) = key.context(tr(INVALID))?;
            let sql = match module {
                "memo" => "SELECT body FROM memos WHERE id=?",
                "todo" => "SELECT coalesce((SELECT note FROM task_info WHERE task_id=?),'')",
                _ => anyhow::bail!("{}", tr(INVALID)),
            };
            lines.push(tr(DOC).into());
            review!();
            let body: String = tx.query_row(sql, [id], |r| r.get(0))?;
            return Ok(Response::Answer(body));
        }
        "memo_save" => {
            let (title, body) = (field(v, "title")?, field(v, "body")?);
            memo::validate(title, body)?;
            lines.push(format!("{}   {title}", tr("Title")));
            lines.push(tr("Local only").into());
            lines.extend(body.split('\n').map(str::to_owned));
            review!();
            memo::save(&tx, key, title, body)?;
        }
        "todo_save" => {
            let title = field(v, "title")?;
            let (due, p, tags) = if let Some(Key(id, _)) = key {
                tx.query_row(
                    "SELECT ifnull(due,''),priority,tags FROM tasks WHERE id=?",
                    [id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )?
            } else {
                (String::new(), 2, String::new())
            };
            let due = v["due"].as_str().unwrap_or(&due);
            let priority = v
                .get("priority")
                .map(|n| n.as_i64().context(tr(INVALID)))
                .transpose()?
                .unwrap_or(p);
            ensure!(
                !title.contains('|') && !due.contains('|'),
                "{}",
                tr(INVALID)
            );
            let text = format!("{title} | {due} | {priority} | {tags}");
            Tasks::validate_new(&text)?;
            lines.extend([
                text.clone(),
                t!("Existing Microsoft To Do sync rules apply."),
            ]);
            review!();
            Tasks::default().save(&tx, key, &text)?;
        }
        "todo_complete" => {
            let k = key.context(tr(INVALID))?;
            let done = v["done"].as_bool().context(tr(INVALID))?;
            let (was,repeat)=tx.query_row("SELECT done,COALESCE(rule,'once') FROM tasks LEFT JOIN task_timing ON id=task_id WHERE id=?",[k.0],
                |r|Ok((r.get::<_,bool>(0)?,r.get::<_,String>(1)?)))?;
            ensure!(done != was, "{}", tr("Task already has that status."));
            lines.push(tr(if done { "Mark done" } else { "Reopen task" }).into());
            if done && repeat != "once" {
                lines.push(t!("Completing may create the next occurrence."));
            }
            lines.push(t!("Existing Microsoft To Do sync rules apply."));
            review!();
            Tasks::default().action(
                ratatui::crossterm::event::KeyCode::Char('D'),
                Some((&tx, k)),
            )?;
        }
        "calendar_save" => {
            let text = calendar::agent_event(
                old.as_ref().map(|o| o.1.as_str()),
                field(v, "title")?,
                field(v, "start")?,
                v["end"].as_str().unwrap_or(""),
            )?;
            let info = Overview::load(&tx, root)?;
            let mut destination = info.choice(key);
            if v["local_only"] == true {
                ensure!(key.is_none(), "{}", tr(INVALID));
                destination.outlook = false;
            }
            lines.push(if destination.outlook {
                info.direction.label().to_owned()
            } else {
                destination.label().to_owned()
            });
            lines.push(text.clone());
            review!();
            Calendar::default().save(&tx, key, &text)?;
            let id = key.map_or_else(|| tx.last_insert_rowid(), |k| k.0);
            destination.apply(&tx, id)?;
            result["destination"] = json!(destination.label());
            result["status"] = json!(Overview::load(&tx, root)?.status(Key(id, 0)).label());
        }
        _ => anyhow::bail!("{}", tr(INVALID)),
    }
    result["id"] = json!(key.map_or_else(|| tx.last_insert_rowid(), |k| k.0));
    tx.commit()?;
    Ok(Response::Answer(result.to_string()))
}

impl App {
    #[cfg(feature = "mail")]
    fn personal_mail(&self, name: &str, v: &Value, approved: Option<&Review>) -> Result<Response> {
        let mut readers = self
            .panes
            .values()
            .filter(|p| crate::addons::canonical_kind(p.kind()) == crate::addons::mail_kind("main"))
            .filter_map(|p| p.agent_mailbox());
        let mail = readers.next().context(tr(MAIL))?;
        ensure!(readers.next().is_none(), "{}", tr(MAIL));
        match name {
            "personal_list" => {
                let rows = mail
                    .workspace_titles(v["query"].as_str().unwrap_or_default())
                    .context(tr(MAIL))?;
                let rows=rows.into_iter().map(|(id,title,date)|json!({"id":id,"title":title,"date":chrono::DateTime::from_timestamp(date,0).map(|d|d.to_rfc3339())})).collect::<Vec<_>>();
                Ok(Response::Answer(serde_json::to_string(&rows)?))
            }
            "personal_read" => {
                let robotou_core::pane::AgentMessage {
                    account,
                    folder,
                    epoch,
                    uid,
                    subject,
                    body,
                } = mail
                    .workspace_body(id(v)?)
                    .context(tr("Open that message in Mail first."))?;
                let lines = vec![
                    format!("{account}  /  {folder}  #{uid}"),
                    subject.into(),
                    tr(DOC).into(),
                ];
                let identity = json!([
                    account,
                    folder,
                    epoch,
                    uid,
                    format!("{:x}", Sha256::digest(body))
                ]);
                Ok(gate(name, v, &identity, lines, approved)?
                    .unwrap_or_else(|| Response::Answer(body.to_owned())))
            }
            "mail_send" => {
                let (to, subject, body) =
                    (field(v, "to")?, field(v, "subject")?, field(v, "body")?);
                ensure!(
                    [subject, to]
                        .iter()
                        .all(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                        && !body.trim().is_empty()
                        && body.len() <= 65536,
                    "{}",
                    tr(INVALID)
                );
                let (from, generation, recipients) = mail
                    .workspace_envelope(to)
                    .context(tr("Check the Mail account and recipients."))?;
                let mut lines = vec![
                    format!("{}   {from}", tr("From")),
                    format!("{}   {to}", tr("To")),
                    recipients.join(", "),
                    format!("{}   {subject}", tr("Subject")),
                    t!("Approval submits this message to the Outbox."),
                ];
                lines.extend(body.split('\n').map(str::to_owned));
                if let Some(card) = gate(
                    name,
                    v,
                    &json!([generation, from, recipients]),
                    lines,
                    approved,
                )? {
                    return Ok(card);
                }
                let ticket = mail
                    .workspace_send(to, subject, body)
                    .context(tr("Not queued. Check storage, addresses and attachments."))?;
                Ok(Response::Answer(
                    json!({"queued":true,"outbox_id":ticket,"delivery":"unconfirmed"}).to_string(),
                ))
            }
            _ => anyhow::bail!("{}", tr(INVALID)),
        }
    }

    fn personal_operation(
        &self,
        name: &str,
        v: &Value,
        approved: Option<&Review>,
    ) -> Result<Response> {
        let which = module(name, v)?;
        ensure!(
            matches!(which, "mail" | "todo" | "memo" | "calendar")
                && crate::addons::is_enabled(which),
            "{}",
            tr("Enable the add-on first.")
        );
        if which == "mail" {
            #[cfg(feature = "mail")]
            return self.personal_mail(name, v, approved);
            #[cfg(not(feature = "mail"))]
            anyhow::bail!("{}", tr(MAIL));
        }
        let root = calendar::data_root(which).context(tr("No local profile"))?;
        local(&root, name, v, approved)
    }
    pub(crate) fn personal_preview(&self, name: &str, v: &Value) -> (Vec<String>, Option<Review>) {
        match self.personal_operation(name, v, None) {
            Ok(Response::Card(lines, stamp)) => (lines, Some(stamp)),
            other => {
                let err = other
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| tr(INVALID).into());
                (vec![err.clone()], Some(Review::Unavailable(err)))
            }
        }
    }
    pub(crate) fn personal_call(
        &mut self,
        chat: u64,
        call: String,
        name: &str,
        v: &Value,
        review: Option<Review>,
    ) {
        if name != "personal_list" && !matches!(review, Some(Review::Personal(_))) {
            let error = match review {
                Some(Review::Unavailable(e)) => e,
                _ => t!("Item changed or unavailable. Review again."),
            };
            self.answer_agent(chat, call, false, error);
            return;
        }
        let res = self.personal_operation(name, v, review.as_ref());
        let (ok, text) = match res {
            Ok(Response::Answer(text)) => (true, text),
            Err(e) => (false, e.to_string()),
            _ => (false, tr(STALE).to_owned()),
        };
        if ok
            && matches!(
                name,
                "memo_save" | "todo_save" | "todo_complete" | "calendar_save"
            )
        {
            for pane in self
                .panes
                .values_mut()
                .filter(|p| matches!(p.kind().context(), "memo" | "calendar" | "todo"))
            {
                pane.run_command("planner.refresh", &[], &mut Ctx::new());
            }
        }
        self.answer_agent(chat, call, ok, text)
    }
}

#[cfg(test)]
mod tests;
