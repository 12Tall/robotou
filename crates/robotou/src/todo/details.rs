//! Optional task data is separate so opening an old profile never rewrites tasks.
use super::*;
use rusqlite::OptionalExtension;

fn check_parent(db: &Connection, Key(id, rev): Key) -> Result<bool> {
    let child = db
        .query_row(
            "SELECT i.parent_id IS NOT NULL FROM tasks t LEFT JOIN task_info i ON i.task_id=t.id
         WHERE t.id=? AND t.revision=?",
            [id, rev],
            |r| r.get::<_, bool>(0),
        )
        .optional()?;
    child.ok_or_else(|| anyhow::anyhow!(tr("Changed elsewhere; reload before editing")))
}

pub(super) fn new_child(db: &Connection, key: Key) -> Result<Action> {
    ensure!(
        !check_parent(db, key)?,
        "{}",
        tr("Select a top-level task first")
    );
    Ok(Action::Edit(Form::Child, String::new()))
}

pub(super) fn details(db: &Connection, Key(id, rev): Key) -> Result<Action> {
    let (list, note, child) = db
        .query_row(
            "SELECT COALESCE(i.list_name,''),COALESCE(i.note,''),i.parent_id IS NOT NULL
         FROM tasks t LEFT JOIN task_info i ON i.task_id=t.id WHERE t.id=? AND t.revision=?",
            [id, rev],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| anyhow::anyhow!(tr("Changed elsewhere; reload before editing")))?;
    if child {
        return Ok(Action::Edit(Form::ChildNote, note));
    }
    // Empty linked lists must also be selectable. Profiles that have never
    // used Microsoft To Do don't have the binding tables.
    let linked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='todo_lists')",
        [],
        |r| r.get(0),
    )?;
    let mut sql = String::from(
        "SELECT DISTINCT list_name FROM task_info JOIN tasks ON id=task_id WHERE list_name<>''",
    );
    if linked {
        sql.push_str(" UNION SELECT name FROM todo_lists WHERE enabled AND name<>''");
    }
    sql.push_str(" ORDER BY list_name COLLATE NOCASE");
    let mut q = db.prepare(&sql)?;
    let lists = q
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let text = if note.is_empty() {
        list
    } else {
        format!("{list} | {note}")
    };
    Ok(Action::Edit(Form::Details(lists), text))
}

pub(super) fn save(db: &Connection, key: Key, form: &Form, text: &str) -> Result<()> {
    let (list, note) = match form {
        Form::ChildNote => ("", text),
        Form::Details(_) => text.split_once('|').unwrap_or((text, "")),
        _ => anyhow::bail!("Expected task details"),
    };
    ensure!(
        !text.chars().any(char::is_control) && !note.contains('|') && text.len() <= 2048,
        "{}",
        tr("Use one short line")
    );
    let Key(id, rev) = key;
    let tx = db.unchecked_transaction()?;
    changed(tx.execute(
        "UPDATE tasks SET revision=revision+1 WHERE id=? AND revision=?",
        [id, rev],
    )?)?;
    tx.execute(
        "INSERT INTO task_info(task_id,list_name,note) VALUES(?,?,?)
        ON CONFLICT(task_id) DO UPDATE SET list_name=excluded.list_name,note=excluded.note",
        params![id, list.trim(), note.trim()],
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn save_child(board: &Tasks, db: &Connection, parent: Key, text: &str) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    ensure!(
        !check_parent(&tx, parent)?,
        "{}",
        tr("Select a top-level task first")
    );
    board.save(&tx, None, text)?;
    tx.execute(
        "INSERT INTO task_info(task_id,parent_id) VALUES(?,?)",
        [tx.last_insert_rowid(), parent.0],
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn delete(db: &Connection, Key(id, rev): Key) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let children: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_info WHERE parent_id=?)",
        [id],
        |r| r.get(0),
    )?;
    ensure!(!children, "{}", tr("Remove subtasks first"));
    changed(tx.execute("DELETE FROM tasks WHERE id=? AND revision=?", [id, rev])?)?;
    tx.execute("DELETE FROM task_info WHERE task_id=?", [id])?;
    tx.execute("DELETE FROM task_timing WHERE task_id=?", [id])?;
    tx.commit()?;
    Ok(())
}
