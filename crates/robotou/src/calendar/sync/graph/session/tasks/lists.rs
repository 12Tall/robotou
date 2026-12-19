//! A local list label is never an account identifier. Only explicitly selected
//! remote IDs can acquire a local label, and a binding never follows a rename.
use super::*;

pub(in super::super) type Directory = BTreeMap<String, String>;

pub(in super::super) fn discover(
    transport: &mut Transport<'_>,
) -> Result<(String, String, Directory)> {
    let mut default = None;
    let mut names = Directory::new();
    let mut seen = HashSet::new();
    for list in pages(transport, Url::parse(LISTS)?)? {
        let id = required(&list, "id")?.to_owned();
        ensure!(seen.insert(id.clone()), "duplicate task list");
        if list["isOwner"] != true || list["isShared"] != false {
            continue;
        }
        let label = required(&list, "displayName")?.trim().to_owned();
        if list["wellknownListName"] == "defaultList" {
            ensure!(
                default.is_none() && !label.is_empty(),
                "invalid default list"
            );
            default = Some((id, label));
        } else if list["wellknownListName"] == "none"
            && !label.is_empty()
            && label.len() <= 256
            && !label.contains('|')
        {
            names.insert(id, label);
        }
    }
    let (id, name) = default.context("no private default list")?;
    Ok((id, name, names))
}

pub(in super::super) fn bind_list(db: &Connection, id: &str, enroll: bool) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    if enroll {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS todo_scope(singleton INTEGER PRIMARY KEY CHECK(singleton=1),list TEXT NOT NULL);")?;
        tx.execute("INSERT OR IGNORE INTO todo_scope VALUES(1,?)", [id])?;
    }
    ensure!(
        !id.is_empty()
            && tx.query_row("SELECT list FROM todo_scope WHERE singleton=1", [], |r| {
                r.get::<_, String>(0)
            })? == id,
        "task list changed"
    );
    // Older databases constrain remote IDs globally. Rebuild atomically,
    // keeping all outstanding nonces and uncertain POST bodies verbatim.
    let legacy:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('todo_link')) AND NOT EXISTS(SELECT 1 FROM pragma_table_info('todo_link') WHERE name='bucket')",[],|r|r.get(0))?;
    if legacy {
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS todo_track; ALTER TABLE todo_link RENAME TO todo_previous;",
        )?;
    }
    tx.execute_batch("CREATE TABLE IF NOT EXISTS todo_lists(
        id TEXT PRIMARY KEY,name TEXT NOT NULL UNIQUE,cutoff INTEGER NOT NULL,cursor TEXT,enabled INTEGER NOT NULL DEFAULT 1);
        CREATE TABLE IF NOT EXISTS todo_queue(list TEXT NOT NULL,remote TEXT NOT NULL,PRIMARY KEY(list,remote));
        CREATE TABLE IF NOT EXISTS todo_trash(local INTEGER PRIMARY KEY,remote TEXT NOT NULL,snapshot TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS todo_link(local INTEGER PRIMARY KEY,remote TEXT,base TEXT,tag TEXT,
            nonce TEXT UNIQUE NOT NULL,sent TEXT,bucket TEXT,UNIQUE(bucket,remote));
        CREATE TRIGGER IF NOT EXISTS todo_track AFTER INSERT ON tasks BEGIN
            INSERT INTO todo_link(local,nonce) VALUES(NEW.id,lower(hex(randomblob(16))));
        END;
        CREATE TABLE IF NOT EXISTS todo_steps(local INTEGER PRIMARY KEY,parent INTEGER NOT NULL,
            remote TEXT,base TEXT NOT NULL,tag TEXT,UNIQUE(parent,remote));")?;
    if legacy {
        tx.execute_batch("INSERT INTO todo_link(local,remote,base,tag,nonce,sent,bucket)
        SELECT local,remote,base,tag,nonce,sent,CASE WHEN remote IS NOT NULL OR sent IS NOT NULL THEN '' END FROM todo_previous;
        DROP TABLE todo_previous;")?;
    }
    tx.execute(
        "INSERT OR IGNORE INTO todo_lists(id,name,cutoff) VALUES(?,'',0)",
        [id],
    )?;
    ensure!(name(&tx, id)?.is_empty(), "default list changed");
    tx.commit()?;
    Ok(())
}

pub(super) fn name(db: &Connection, id: &str) -> Result<String> {
    Ok(db.query_row("SELECT name FROM todo_lists WHERE id=?", [id], |r| r.get(0))?)
}

fn used(db: &Connection, label: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM todo_lists WHERE name=?1 COLLATE NOCASE)
        OR EXISTS(SELECT 1 FROM task_info WHERE list_name=?1 COLLATE NOCASE)",
        [label],
        |r| r.get(0),
    )?)
}

pub(in super::super) fn choose(
    db: &Connection,
    available: &Directory,
    ui: &dyn Dialog,
) -> Result<()> {
    if available.is_empty()
        || !ui.ask(
            tr("Choose additional private Microsoft To Do lists? Existing bindings stay active.")
                .into(),
        )?
    {
        return Ok(());
    }
    for (id, label) in available {
        let bound: Option<String> = db
            .query_row("SELECT name FROM todo_lists WHERE id=?", [id], |r| r.get(0))
            .optional()?;
        let mut alias = bound.clone().unwrap_or_else(|| label.clone());
        if bound.is_none() {
            let mut n = 2;
            while used(db, &alias)? {
                alias = format!("{label} ({n})");
                n += 1;
            }
        }
        let question = if bound.is_some() {
            tr("Keep syncing this list? No pauses sync without deleting local data.")
        } else {
            tr("Link this list? Existing local tasks stay private. New tasks require manual approval.")
        };
        let yes = ui.ask(format!(
            "Microsoft To Do: {label}\nrobotou: {alias}\n{question}"
        ))?;
        ensure!(ui.active(), "cancelled");
        if bound.is_some() {
            db.execute(
                "UPDATE todo_lists SET enabled=? WHERE id=? AND name<>''",
                params![yes, id],
            )?;
        } else if yes {
            let tx = db.unchecked_transaction()?;
            ensure!(!used(&tx, &alias)?, "task list changed");
            tx.execute("INSERT INTO todo_lists(id,name,cutoff) VALUES(?,?,(SELECT coalesce(max(id),0) FROM tasks))",params![id,alias])?;
            tx.commit()?;
        }
    }
    Ok(())
}

pub(in super::super) fn sync_bound(
    db: &Connection,
    default: &str,
    available: &Directory,
    transport: &mut Transport<'_>,
    upload: bool,
    ui: Option<&dyn Dialog>,
) -> Result<bool> {
    bind_list(db, default, false)?;
    let ids = db
        .prepare("SELECT id FROM todo_lists WHERE enabled ORDER BY name")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut pending = false;
    for id in ids {
        if id != default && !available.contains_key(&id) {
            pending = true;
            continue;
        }
        pending |= feed::sync(db, &id, transport, upload, ui)?;
    }
    Ok(pending)
}
