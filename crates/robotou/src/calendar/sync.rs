//! Local reconciliation boundary. No tokens, HTTP or automatic account enrollment.
use super::*;
pub(crate) use graph::{calendar_direction, outlook_sync, scheduled, todo_summary, SyncPanel};
use rusqlite::OptionalExtension;

mod graph;
#[cfg(test)]
mod review_tests;

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct Remote {
    id: String,
    etag: String,
    spec: String,
    transaction: Option<String>,
}

#[derive(Clone)]
enum Change {
    Put(Remote),
    // Do not discard unrelated changes when a valid Outlook event is
    // outside the editor's vocabulary. Block writes to that ID instead.
    Unsupported(String, &'static str),
    // Only a verified deletion. Missing pages, date-window exits and cancellations
    // must not be translated into this variant.
    Removed(String),
}

struct Page {
    changes: Vec<Change>,
    cursor: String,
    more: bool,
}

enum Write {
    Create {
        transaction: String,
        spec: String,
    },
    Update {
        id: String,
        etag: String,
        spec: String,
    },
    Delete {
        id: String,
        etag: String,
    },
}

trait Peer {
    fn scope(&self) -> (&str, &str);
    fn window_start(&self) -> Option<NaiveDate> {
        None
    }
    // None means an expired continuation, not an empty or incomplete page.
    fn changes(&mut self, cursor: &str) -> Result<Option<Page>>;
    // A delta never repeats an unchanged event just because the importer
    // learned to represent it. Recovery must never infer a deletion.
    fn retry_skipped(&mut self, _id: &str) -> Result<Option<Change>> {
        Ok(None)
    }
    // Implementations must deduplicate creates by transaction ID, condition
    // updates and deletes on the supplied ETag, and fail on any uncertainty.
    fn send(&mut self, write: &Write) -> Result<Change>;
}

// Installation is explicit: no tables, triggers or exports for local-only
// profiles. Existing private rows are not enrolled by connecting a calendar.
pub(crate) fn bind(db: &Connection, account: &str, folder: &str) -> Result<()> {
    ensure!(
        !account.is_empty() && !folder.is_empty(),
        "missing sync identity"
    );
    let tx = db.unchecked_transaction()?;
    tx.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS sync_scope(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            account TEXT NOT NULL, folder TEXT NOT NULL,
            cursor TEXT NOT NULL DEFAULT '', generation INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS sync_link(
            local_id INTEGER PRIMARY KEY, remote_id TEXT UNIQUE, etag TEXT, base TEXT,
            txid TEXT UNIQUE NOT NULL, sent TEXT, delete_ok INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS sync_conflicts(
            local_id INTEGER PRIMARY KEY, local_spec TEXT, remote_spec TEXT, remote_etag TEXT);
        CREATE TABLE IF NOT EXISTS sync_unsupported(remote_id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS sync_trash(
            local_id INTEGER PRIMARY KEY, remote_id TEXT NOT NULL, spec TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS sync_track AFTER INSERT ON events BEGIN
            INSERT INTO sync_link(local_id,txid) VALUES(NEW.id,lower(hex(randomblob(16))));
        END;",
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO sync_scope(singleton,account,folder) VALUES(1,?,?)",
        [account, folder],
    )?;
    state(&tx, (account, folder))?;
    if !has_skip_reason(&tx)? {
        tx.execute_batch("ALTER TABLE sync_unsupported ADD COLUMN reason TEXT")?;
    }
    tx.commit()?;
    Ok(())
}

fn has_skip_reason(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sync_unsupported') WHERE name='reason')",
        [],
        |r| r.get(0),
    )?)
}

fn state(db: &Connection, (account, folder): (&str, &str)) -> Result<(String, i64)> {
    db.query_row(
        "SELECT cursor,generation FROM sync_scope WHERE account=? AND folder=?",
        [account, folder],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .context("calendar identity not bound")
}

// Reject a stale page or receipt from a competing sync worker. Calendar edits
// during I/O are fine: we always compare against the live row in the transaction.
fn advance(db: &Connection, generation: i64, cursor: Option<&str>) -> Result<()> {
    changed(db.execute(
        "UPDATE sync_scope SET cursor=coalesce(?,cursor),generation=generation+1
                        WHERE generation=?",
        params![cursor, generation],
    )?)
}

fn approve_delete(db: &Connection, id: i64, etag: &str) -> Result<()> {
    changed(db.execute(
        "UPDATE sync_link SET delete_ok=1 WHERE local_id=? AND etag=?
        AND NOT EXISTS(SELECT 1 FROM events WHERE id=local_id)
        AND local_id NOT IN (SELECT local_id FROM sync_conflicts)",
        params![id, etag],
    )?)
}

fn acknowledge(db: &Connection, local: i64, remote: &Remote, spec: &str) -> Result<()> {
    ensure!(
        !remote.id.is_empty() && !remote.etag.is_empty(),
        "invalid remote version"
    );
    changed(db.execute(
        "UPDATE sync_link SET remote_id=?,etag=?,base=?,sent=NULL,delete_ok=0
        WHERE local_id=?",
        params![remote.id, remote.etag, spec, local],
    )?)
}

fn forget(db: &Connection, local: i64) -> Result<()> {
    changed(db.execute("DELETE FROM sync_link WHERE local_id=?", [local])?)
}

// A UTC delta can echo a locally stored +08:00 event. DateTime equality
// compares instants; calendar-based recurrence can also depend on the civil day.
fn align_offset(incoming: String, base: &str, current: Option<&str>) -> Result<String> {
    let event = Event::parse(&incoming)?;
    for spec in std::iter::once(base).chain(current) {
        if spec == incoming {
            return Ok(incoming);
        }
        let saved = Event::parse(spec)?;
        if event == saved
            && (event.repeat.can_shift_date()
                || event.start.date_naive() == saved.start.date_naive())
        {
            return Ok(spec.to_owned());
        }
    }
    Ok(incoming)
}

fn receive(db: &Connection, change: &Change) -> Result<()> {
    let (id, remote) = match change {
        Change::Put(item) => (item.id.as_str(), Some(item)),
        Change::Removed(id) => (id.as_str(), None),
        Change::Unsupported(id, reason) => {
            db.execute(
                "INSERT INTO sync_unsupported(remote_id,reason) VALUES(?,?)
                 ON CONFLICT(remote_id) DO UPDATE SET reason=excluded.reason
                 WHERE coalesce(sync_unsupported.reason,'') NOT IN ('exception','cancelled_occurrence')
                   AND (sync_unsupported.reason IS NOT 'cancelled'
                        OR excluded.reason IN ('exception','cancelled_occurrence'))",
                params![id, reason],
            )?;
            return Ok(());
        }
    };
    ensure!(!id.is_empty(), "empty remote id");
    // Delta pages (including resumed and later runs) can repeat a master without
    // its exceptions. Only a verified removal can retire an occurrence block.
    // Older databases used "cancelled" for both single events and occurrences.
    let incoming = if let Some(item) = remote {
        let event = Event::parse(&item.spec)?;
        let reason = db
            .query_row(
                "SELECT reason FROM sync_unsupported WHERE remote_id=?",
                [id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        if matches!(
            reason.as_deref(),
            Some("exception" | "cancelled_occurrence")
        ) || (reason.as_deref() == Some("cancelled") && !event.repeat.once())
        {
            return Ok(());
        }
        Some(event.draft())
    } else {
        None
    };
    db.execute("DELETE FROM sync_unsupported WHERE remote_id=?", [id])?;
    let etag = remote.map(|e| e.etag.as_str());
    ensure!(etag != Some(""), "missing remote version");
    // The first delta after a lost POST may already contain a subsequent
    // server edit. Recover the binding with the *sent* body as the common
    // ancestor, then use the same three-way comparison as for known events.
    if let Some(transaction) = remote.and_then(|e| e.transaction.as_deref()) {
        db.execute(
            "UPDATE sync_link SET remote_id=?,etag=?,base=sent,sent=NULL
            WHERE txid=? AND remote_id IS NULL AND sent IS NOT NULL",
            params![id, etag, transaction],
        )?;
    }
    let link = db
        .query_row(
            "SELECT l.local_id,l.base,l.etag,e.revision,e.spec FROM sync_link l
        LEFT JOIN events e ON e.id=l.local_id WHERE l.remote_id=?",
            [id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((local, base, old_etag, rev, current)) = link else {
        let (Some(event), Some(spec)) = (remote, incoming.as_deref()) else {
            return Ok(());
        };
        Calendar::default().save(db, None, spec)?;
        return acknowledge(db, db.last_insert_rowid(), event, spec);
    };
    let incoming = incoming
        .map(|s| align_offset(s, &base, current.as_deref()))
        .transpose()?;
    // A conflict stays blocked until explicitly resolved. Keep the original
    // local snapshot even if later edits or a local delete change the row.
    if db.execute(
        "UPDATE sync_conflicts SET remote_spec=?,remote_etag=? WHERE local_id=?",
        params![incoming, etag, local],
    )? != 0
    {
        return Ok(());
    }
    if incoming.as_deref() == Some(base.as_str()) && etag == Some(old_etag.as_str()) {
        return Ok(());
    }
    let remote_changed = incoming.as_deref() != Some(base.as_str());
    if current != incoming && remote_changed {
        if current.as_deref() != Some(base.as_str()) {
            db.execute(
                "INSERT INTO sync_conflicts(local_id,local_spec,remote_spec,remote_etag)
                        VALUES(?,?,?,?)",
                params![local, current, incoming, etag],
            )?;
            return Ok(());
        }
        let key = Key(local, rev.context("missing local version")?);
        if let Some(spec) = &incoming {
            Calendar::default().save(db, Some(key), spec)?;
        } else {
            db.execute(
                "INSERT INTO sync_trash(local_id,remote_id,spec) VALUES(?,?,?)",
                params![local, id, base],
            )?;
            Calendar::default().delete(db, key)?;
        }
    }
    match (remote, incoming) {
        (Some(event), Some(spec)) => acknowledge(db, local, event, &spec),
        _ => forget(db, local),
    }
}

// Keep the current local row private, and resume tracking the cloud copy
// separately. A deletion on either side never issues a compensating POST.
fn resolve(
    db: &Connection,
    mut ask: impl FnMut(Option<&str>, Option<&str>) -> Result<bool>,
) -> Result<()> {
    let conflicts = db
        .prepare(
            "SELECT c.local_id,l.remote_id,e.spec,c.remote_spec,c.remote_etag,l.txid
        FROM sync_conflicts c JOIN sync_link l ON l.local_id=c.local_id
        LEFT JOIN events e ON e.id=c.local_id
        WHERE l.remote_id NOT IN (SELECT remote_id FROM sync_unsupported) ORDER BY c.local_id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (local, id, current, remote, etag, link) in conflicts {
        if !ask(current.as_deref(), remote.as_deref())? {
            continue;
        }
        let tx = db.unchecked_transaction()?;
        changed(tx.execute(
            "DELETE FROM sync_conflicts WHERE local_id=? AND remote_spec IS ? AND remote_etag IS ?
            AND (SELECT spec FROM events WHERE id=local_id) IS ?
            AND NOT EXISTS(SELECT 1 FROM sync_unsupported WHERE remote_id=?)
            AND EXISTS(SELECT 1 FROM sync_link WHERE local_id=? AND remote_id=? AND txid=?)",
            params![local, remote, etag, current, id, local, id, link],
        )?)?;
        forget(&tx, local)?;
        if let Some(spec) = remote {
            let item = Remote {
                id,
                etag: etag.context("missing conflict version")?,
                spec,
                transaction: None,
            };
            Calendar::default().save(&tx, None, &item.spec)?;
            acknowledge(&tx, tx.last_insert_rowid(), &item, &item.spec)?;
        }
        changed(tx.execute("UPDATE sync_scope SET generation=generation+1", [])?)?;
        tx.commit()?;
    }
    Ok(())
}

// A durable outbox derived from the last acknowledged version and the live
// events table. Multiple offline edits coalesce. Freeze just the first POST
// payload, so retrying its transaction ID can never send a different body.
fn prepare(
    db: &Connection,
    local: i64,
    review: &mut impl FnMut(&Write, &str, bool) -> Result<bool>,
) -> Result<Option<Write>> {
    let row = db
        .query_row(
            "SELECT l.remote_id,l.etag,l.txid,l.sent,e.spec,l.delete_ok,l.base
        FROM sync_link l LEFT JOIN events e ON e.id=l.local_id
        WHERE l.local_id=? AND l.local_id NOT IN (SELECT local_id FROM sync_conflicts)
        AND (l.remote_id IS NULL OR e.spec IS NOT l.base)",
            [local],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, bool>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((remote, etag, transaction, sent, current, approved, base)) = row else {
        return Ok(None);
    };
    let write = match (remote, current.clone()) {
        (None, None) => {
            if sent.is_none() {
                db.execute(
                    "DELETE FROM sync_link WHERE local_id=? AND remote_id IS NULL AND sent IS NULL
                    AND NOT EXISTS(SELECT 1 FROM events WHERE id=local_id)",
                    [local],
                )?;
            }
            None
        }
        (None, Some(spec)) => {
            let spec = sent.unwrap_or(spec);
            Some(Write::Create { transaction, spec })
        }
        (Some(id), Some(spec)) => Some(Write::Update {
            id,
            etag: etag.context("missing ETag")?,
            spec,
        }),
        (Some(id), None) => Some(Write::Delete {
            id,
            etag: etag.context("missing ETag")?,
        }),
    };
    let Some(write) = write else { return Ok(None) };
    // No transaction across terminal input. Recheck the exact proposal before
    // freezing the POST or approving a deletion of a particular version.
    if !review(&write, base.as_deref().unwrap_or_default(), approved)? {
        return Ok(None);
    }
    let tx = db.unchecked_transaction()?;
    match &write {
        Write::Create { transaction, spec } => changed(tx.execute(
            "UPDATE sync_link SET sent=? WHERE local_id=? AND txid=? AND remote_id IS NULL
             AND (sent IS NULL OR sent=?) AND (SELECT spec FROM events WHERE id=local_id)=?",
            params![spec, local, transaction, spec, current],
        )?)?,
        Write::Update { etag, .. } => changed(tx.execute(
            "UPDATE sync_link SET delete_ok=0 WHERE local_id=? AND etag=?
             AND (SELECT spec FROM events WHERE id=local_id)=?",
            params![local, etag, current],
        )?)?,
        Write::Delete { etag, .. } => approve_delete(&tx, local, etag)?,
    }
    tx.commit()?;
    Ok(Some(write))
}

fn receipt(db: &Connection, local: i64, write: &Write, reply: Change) -> Result<()> {
    match (write, reply) {
        (Write::Delete { id, .. }, Change::Removed(deleted)) if *id == deleted => forget(db, local),
        (Write::Create { transaction, spec }, Change::Put(e))
            if e.transaction.as_ref() == Some(transaction)
                && Event::parse(&e.spec)?.draft() == *spec =>
        {
            acknowledge(db, local, &e, spec)
        }
        (Write::Update { id, spec, .. }, Change::Put(e))
            if *id == e.id && Event::parse(&e.spec)?.draft() == *spec =>
        {
            acknowledge(db, local, &e, spec)
        }
        _ => anyhow::bail!("calendar write receipt does not match request"),
    }
}

#[cfg(test)]
fn run(db: &Connection, peer: &mut impl Peer) -> Result<()> {
    reviewed_run(db, peer, |write, _, approved| {
        Ok(!matches!(write, Write::Delete { .. }) || approved)
    })
}

// A delta link fixes the date range of its first request. Drain it before
// changing ranges so removals from the old window are still verified.
fn roll_due(db: &Connection, start: NaiveDate) -> Result<bool> {
    // Scheduled sync opens an already bound database without calling bind().
    let tracked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sync_scope') WHERE name='window_start')",
        [],
        |r| r.get(0),
    )?;
    if !tracked {
        db.execute_batch("ALTER TABLE sync_scope ADD COLUMN window_start TEXT")?;
    }
    let saved: Option<String> = db.query_row(
        "SELECT window_start FROM sync_scope WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    // Older profiles have no reliable window date. Rebase once after
    // completing their saved nextLink/deltaLink, never by guessing its age.
    let Some(saved) = saved else {
        return Ok(true);
    };
    Ok((start - saved.parse::<NaiveDate>()?).num_days() >= 30)
}

fn reviewed_run(
    db: &Connection,
    peer: &mut impl Peer,
    mut review: impl FnMut(&Write, &str, bool) -> Result<bool>,
) -> Result<()> {
    let (account, folder) = peer.scope();
    let scope = (account.to_owned(), folder.to_owned());
    let bound = (scope.0.as_str(), scope.1.as_str());
    let (mut cursor, mut generation) = state(db, bound)?;
    let window = peer.window_start();
    let mut roll = match window {
        Some(start) => roll_due(db, start)?,
        None => false,
    };
    let mut seen = std::collections::HashSet::new();
    loop {
        ensure!(seen.insert(cursor.clone()), "repeated calendar page");
        ensure!(peer.scope() == bound, "calendar identity changed");
        let Some(page) = peer.changes(&cursor)? else {
            // At most one fresh scan per run, even if its nextLink expires too.
            ensure!(
                window.is_some() && !seen.contains(""),
                "calendar cursor expired"
            );
            cursor.clear();
            continue;
        };
        ensure!(
            peer.scope() == bound
                && !page.cursor.is_empty()
                && (!page.more || cursor != page.cursor),
            "invalid calendar page"
        );
        let tx = db.unchecked_transaction()?;
        advance(&tx, generation, Some(&page.cursor))?;
        if cursor.is_empty() {
            // Commit the date with the first *successful* page. A failed
            // refresh keeps the old cursor; a later failure resumes this scan.
            if let Some(start) = window {
                tx.execute(
                    "UPDATE sync_scope SET window_start=? WHERE singleton=1",
                    [start.to_string()],
                )?;
            }
            roll = false;
        }
        for change in &page.changes {
            receive(&tx, change)?;
        }
        tx.commit()?;
        generation += 1;
        cursor = page.cursor;
        if !page.more {
            if !roll {
                break;
            }
            cursor.clear();
        }
    }
    // Revisit only markers from before reason tracking or the old UTC-only
    // importer, after applying fresh deltas. Current exceptions stay blocked.
    let retry = db
        .prepare(
            "SELECT remote_id FROM sync_unsupported
        WHERE reason IS NULL OR reason='timezone' ORDER BY remote_id",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in retry {
        ensure!(peer.scope() == bound, "calendar identity changed");
        let Some(change) = peer.retry_skipped(&id)? else {
            continue;
        };
        ensure!(
            peer.scope() == bound
                && match &change {
                    Change::Put(event) => event.id == id,
                    Change::Unsupported(key, _) => *key == id,
                    Change::Removed(_) => false,
                },
            "invalid skipped event response"
        );
        let tx = db.unchecked_transaction()?;
        advance(&tx, generation, None)?;
        receive(&tx, &change)?;
        tx.commit()?;
        generation += 1;
    }

    let ids = db
        .prepare(
            "SELECT local_id FROM sync_link LEFT JOIN events ON id=local_id
        WHERE (remote_id IS NULL OR spec IS NOT base)
        AND local_id NOT IN (SELECT local_id FROM sync_conflicts)
        AND (remote_id IS NULL OR remote_id NOT IN (SELECT remote_id FROM sync_unsupported)) ORDER BY local_id",
        )?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        let Some(write) = prepare(db, id, &mut review)? else {
            continue;
        };
        dispatch(db, peer, bound, generation, id, &write)?;
        generation += 1;
    }
    Ok(())
}

fn dispatch(
    db: &Connection,
    peer: &mut impl Peer,
    bound: (&str, &str),
    generation: i64,
    id: i64,
    write: &Write,
) -> Result<()> {
    ensure!(
        peer.scope() == bound && state(db, bound)?.1 == generation,
        "stale sync worker"
    );
    let reply = peer.send(write)?;
    ensure!(peer.scope() == bound, "calendar identity changed");
    let tx = db.unchecked_transaction()?;
    advance(&tx, generation, None)?;
    receipt(&tx, id, write, reply)?;
    tx.commit()?;
    Ok(())
}
