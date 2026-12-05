//! Changes made in the data view's grid and not yet saved, and the SQL that saves them. Ported
//! from draft PR #8 (`edits.rs`). A row is found again by its primary key, or by its rowid when
//! the table has none; [`key_query`] asks the database which. The pane runs the statements in a
//! savepoint and checks that each changes exactly one row.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use robotou_core::t;

use crate::export::{literal, quote_ident};
use crate::{Cell, QueryResult};

/// The savepoint a save runs in.
pub const SAVEPOINT: &str = "robotou_save";

/// The names SQLite answers with the implicit rowid, unless a column has taken them.
const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// How a row of the table is found again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    /// The primary key's columns, in key order.
    Columns(Vec<String>),
    /// The implicit rowid, selected under this name.
    Rowid(String),
}

impl Key {
    fn columns(&self) -> Vec<&str> {
        match self {
            Self::Columns(names) => names.iter().map(String::as_str).collect(),
            Self::Rowid(name) => vec![name.as_str()],
        }
    }
}

/// One read-only query telling whether `table` (in `main`) can be edited and how its rows are
/// found: a row per column with the table's type, whether it is WITHOUT ROWID, the column's
/// name and its place in the primary key. Read by [`key_from`].
pub fn key_query(table: &str) -> String {
    format!(
        "SELECT l.type, l.wr, c.name, c.pk \
         FROM pragma_table_list AS l LEFT JOIN pragma_table_info(l.name) AS c \
         WHERE l.schema = 'main' AND l.name = '{}' COLLATE NOCASE ORDER BY c.cid",
        table.replace('\'', "''")
    )
}

/// The key of the table [`key_query`] described, or why it cannot be edited.
pub fn key_from(result: &QueryResult) -> Result<Key> {
    let first = result.rows.first().with_context(|| t!("no such table"))?;
    let text = |cell: &Cell| match cell {
        Cell::Text {
            text,
            truncated: false,
        } => Some(text.clone()),
        _ => None,
    };
    match first.first().and_then(text).as_deref() {
        Some("table") => {}
        Some(kind) => bail!(
            "{}",
            t!("only tables can be edited; this is a {kind}", kind)
        ),
        None => bail!("{}", t!("no such table")),
    }
    let mut key = Vec::new();
    let mut names = Vec::new();
    for row in &result.rows {
        let Some(name) = row.get(2).and_then(text) else {
            continue;
        };
        if let Some(Cell::Integer(place)) = row.get(3) {
            if *place > 0 {
                key.push((*place, name.clone()));
            }
        }
        names.push(name);
    }
    if !key.is_empty() {
        key.sort();
        return Ok(Key::Columns(
            key.into_iter().map(|(_, name)| name).collect(),
        ));
    }
    if matches!(first.get(1), Some(Cell::Integer(1))) {
        bail!(
            "{}",
            t!("the table is WITHOUT ROWID and has no primary key")
        );
    }
    ROWID_NAMES
        .iter()
        .find(|rowid| !names.iter().any(|n| n.eq_ignore_ascii_case(rowid)))
        .map(|name| Key::Rowid(name.to_string()))
        .context(
            "the table has no primary key, and columns named rowid, _rowid_ and oid hide its rowid",
        )
}

/// A cell's new value. Text is stored as typed; the column's type affinity converts it as an
/// INSERT would (`42` into an INTEGER column is the number 42).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Null,
    Text(String),
}

impl Value {
    fn literal(&self) -> String {
        match self {
            Self::Null => "NULL".into(),
            Self::Text(text) => format!("'{}'", text.replace('\'', "''")),
        }
    }
}

/// `cell` as the text to start editing from, or `None` when the result does not hold it whole
/// (cut text, blobs), so editing it would save the cut value.
pub fn edit_text(cell: &Cell) -> Option<String> {
    match cell {
        Cell::Null => Some(String::new()),
        Cell::Text {
            text,
            truncated: false,
        } => Some(text.clone()),
        Cell::Integer(_) | Cell::Real(_) => {
            literal(cell).filter(|_| !matches!(cell, Cell::Real(n) if !n.is_finite()))
        }
        Cell::Text { .. } | Cell::Blob { .. } => None,
    }
}

/// The edits of one table, by row key (the key columns' values as SQL literals).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edits {
    pub table: String,
    pub key: Key,
    updates: BTreeMap<Vec<String>, BTreeMap<String, Value>>,
    deletes: BTreeSet<Vec<String>>,
    /// New rows: the values set, by column; the others take their defaults.
    inserts: Vec<BTreeMap<String, Value>>,
}

impl Edits {
    pub fn new(table: &str, key: Key) -> Self {
        Self {
            table: table.to_string(),
            key,
            updates: BTreeMap::new(),
            deletes: BTreeSet::new(),
            inserts: Vec::new(),
        }
    }

    /// The key of `row` of a result with `columns`, or why the row cannot be edited.
    pub fn row_key(&self, columns: &[String], row: &[Cell]) -> Result<Vec<String>> {
        self.key
            .columns()
            .into_iter()
            .map(|name| {
                let index = columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(name))
                    .with_context(|| t!("the result has no key column {name}", name))?;
                row.get(index).and_then(literal).context(
                    "the row's key is cut text or a blob, so the row cannot be found again",
                )
            })
            .collect()
    }

    /// Sets `column` of the row `key` to `value`; setting it back to `original` drops the change.
    pub fn set(&mut self, key: Vec<String>, column: &str, value: Value, original: &Cell) {
        let unchanged = match (&value, original) {
            (Value::Null, Cell::Null) => true,
            (Value::Text(text), cell) if !matches!(cell, Cell::Null) => {
                edit_text(cell).as_ref() == Some(text)
            }
            _ => false,
        };
        let changes = self.updates.entry(key.clone()).or_default();
        if unchanged {
            changes.remove(column);
        } else {
            changes.insert(column.to_string(), value);
        }
        if changes.is_empty() {
            self.updates.remove(&key);
        }
    }

    /// The pending value of `column` of the row `key`.
    pub fn pending(&self, key: &[String], column: &str) -> Option<&Value> {
        self.updates.get(key)?.get(column)
    }

    /// Marks the row `key` deleted, or not any more. True when it is now marked.
    pub fn toggle_delete(&mut self, key: Vec<String>) -> bool {
        if self.deletes.remove(&key) {
            return false;
        }
        self.deletes.insert(key);
        true
    }

    pub fn is_deleted(&self, key: &[String]) -> bool {
        self.deletes.contains(key)
    }

    /// Adds a new row, all defaults so far. Returns its number among the new rows.
    pub fn add_row(&mut self) -> usize {
        self.inserts.push(BTreeMap::new());
        self.inserts.len() - 1
    }

    /// New rows waiting to be inserted.
    pub fn new_rows(&self) -> usize {
        self.inserts.len()
    }

    /// The value set for `column` of new row `row`; `None` leaves the default.
    pub fn new_value(&self, row: usize, column: &str) -> Option<&Value> {
        self.inserts.get(row)?.get(column)
    }

    pub fn set_new(&mut self, row: usize, column: &str, value: Value) {
        if let Some(values) = self.inserts.get_mut(row) {
            values.insert(column.to_string(), value);
        }
    }

    /// Drops new row `row`.
    pub fn remove_new(&mut self, row: usize) {
        if row < self.inserts.len() {
            self.inserts.remove(row);
        }
    }

    /// Rows changed, deleted or added.
    pub fn count(&self) -> usize {
        self.updates
            .keys()
            .filter(|key| !self.deletes.contains(*key))
            .count()
            + self.deletes.len()
            + self.inserts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// The statements that save the edits: UPDATEs, then DELETEs (a deleted row is not updated
    /// first), then INSERTs. Each must change exactly one row.
    pub fn statements(&self) -> Vec<String> {
        let table = quote_ident(&self.table);
        let mut out = Vec::new();
        for (key, changes) in &self.updates {
            if self.deletes.contains(key) {
                continue;
            }
            let set = changes
                .iter()
                .map(|(column, value)| format!("{} = {}", quote_ident(column), value.literal()))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(format!(
                "UPDATE {table} SET {set} WHERE {}",
                self.predicate(key)
            ));
        }
        for key in &self.deletes {
            out.push(format!("DELETE FROM {table} WHERE {}", self.predicate(key)));
        }
        for values in &self.inserts {
            if values.is_empty() {
                out.push(format!("INSERT INTO {table} DEFAULT VALUES"));
                continue;
            }
            let columns: Vec<String> = values.keys().map(|c| quote_ident(c)).collect();
            let literals: Vec<String> = values.values().map(Value::literal).collect();
            out.push(format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                columns.join(", "),
                literals.join(", ")
            ));
        }
        out
    }

    fn predicate(&self, key: &[String]) -> String {
        self.key
            .columns()
            .into_iter()
            .zip(key)
            .map(|(column, value)| {
                if value == "NULL" {
                    format!("{} IS NULL", quote_ident(column))
                } else {
                    format!("{} = {value}", quote_ident(column))
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(t: &str) -> Cell {
        Cell::Text {
            text: t.into(),
            truncated: false,
        }
    }

    #[test]
    fn statements_update_then_delete_and_quote_everything() {
        let mut edits = Edits::new("my \"t\"", Key::Columns(vec!["id".into(), "k".into()]));
        let columns = ["k".to_string(), "id".to_string(), "name".to_string()];
        let one = edits
            .row_key(&columns, &[text("a'b"), Cell::Integer(1), text("x")])
            .unwrap();
        assert_eq!(one, ["1", "'a''b'"], "in key order");
        let two = edits
            .row_key(&columns, &[Cell::Null, Cell::Real(2.0), Cell::Null])
            .unwrap();
        edits.set(one.clone(), "name", Value::Text("it's".into()), &text("x"));
        edits.set(one.clone(), "k", Value::Null, &text("a'b"));
        edits.set(two.clone(), "name", Value::Text("y".into()), &Cell::Null);
        assert!(edits.toggle_delete(two.clone()));
        assert_eq!(edits.count(), 2);
        assert_eq!(
            edits.statements(),
            [
                "UPDATE \"my \"\"t\"\"\" SET \"k\" = NULL, \"name\" = 'it''s' WHERE \"id\" = 1 AND \"k\" = 'a''b'",
                "DELETE FROM \"my \"\"t\"\"\" WHERE \"id\" = 2.0 AND \"k\" IS NULL",
            ]
        );
        assert!(!edits.toggle_delete(two.clone()));
        assert_eq!(edits.statements().len(), 2, "two is updated again");
        edits.set(two, "name", Value::Null, &Cell::Null);
        // Back to the original value: no change left.
        edits.set(one.clone(), "name", Value::Text("x".into()), &text("x"));
        edits.set(one.clone(), "k", Value::Text("a'b".into()), &text("a'b"));
        assert!(edits.is_empty());
        assert!(edits.statements().is_empty());
    }

    #[test]
    fn new_rows_are_inserted_after_the_other_changes() {
        let mut edits = Edits::new("t", Key::Rowid("rowid".into()));
        edits.toggle_delete(vec!["3".into()]);
        let first = edits.add_row();
        let second = edits.add_row();
        edits.set_new(first, "name", Value::Text("it's".into()));
        edits.set_new(first, "age", Value::Null);
        assert_eq!(
            edits.new_value(first, "name"),
            Some(&Value::Text("it's".into()))
        );
        assert_eq!(edits.new_value(second, "name"), None);
        assert_eq!(edits.count(), 3);
        assert_eq!(
            edits.statements(),
            [
                "DELETE FROM \"t\" WHERE \"rowid\" = 3",
                "INSERT INTO \"t\" (\"age\", \"name\") VALUES (NULL, 'it''s')",
                "INSERT INTO \"t\" DEFAULT VALUES",
            ]
        );
        edits.remove_new(first);
        assert_eq!(edits.new_rows(), 1);
        assert_eq!(
            edits.new_value(0, "name"),
            None,
            "the second is now the first"
        );
    }

    #[test]
    fn rows_and_cells_that_are_not_held_whole_cannot_be_edited() {
        let edits = Edits::new("t", Key::Rowid("_rowid_".into()));
        let cut = Cell::Text {
            text: "abc".into(),
            truncated: true,
        };
        assert!(edits
            .row_key(&["_rowid_".into()], std::slice::from_ref(&cut))
            .is_err());
        assert!(edits.row_key(&["x".into()], &[Cell::Integer(1)]).is_err());
        assert_eq!(
            edits
                .row_key(&["_ROWID_".into()], &[Cell::Integer(4)])
                .unwrap(),
            ["4"]
        );
        assert_eq!(edit_text(&cut), None);
        assert_eq!(edit_text(&Cell::Blob { bytes: 3 }), None);
        assert_eq!(edit_text(&Cell::Real(1.0)).as_deref(), Some("1.0"));
        assert_eq!(edit_text(&Cell::Real(f64::INFINITY)), None);
        assert_eq!(edit_text(&Cell::Null).as_deref(), Some(""));
        // 42 typed over the integer 42 is no change; '' over NULL is one.
        let mut edits = Edits::new("t", Key::Rowid("rowid".into()));
        edits.set(
            vec!["1".into()],
            "n",
            Value::Text("42".into()),
            &Cell::Integer(42),
        );
        assert!(edits.is_empty());
        edits.set(
            vec!["1".into()],
            "n",
            Value::Text(String::new()),
            &Cell::Null,
        );
        assert_eq!(edits.count(), 1);
    }
}
