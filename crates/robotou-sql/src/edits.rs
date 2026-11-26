//! Pending grid edits, the SQL they turn into, and the check whether a result can be edited.

use std::collections::{BTreeMap, BTreeSet};

use crate::db::{ColumnMeta, Dialect};
use crate::schema::{Schema, TableKind};
use crate::value::Value;

/// Names SQLite gives the implicit row id.
const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// Quotes an identifier with double quotes, doubling embedded quotes.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Identifies one row of a table: its primary key values, or the implicit row id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowKey {
    /// Primary key columns (in key order) and the row's values for them.
    Pk {
        /// Key column names.
        columns: Vec<String>,
        /// Values of those columns in the row as loaded.
        values: Vec<Value>,
    },
    /// The implicit rowid of a table without a usable primary key.
    Rowid(i64),
}

impl RowKey {
    /// The WHERE condition that matches this row (`IS NULL` for NULL key values).
    fn predicate(&self, dialect: Dialect) -> String {
        match self {
            RowKey::Pk { columns, values } => columns
                .iter()
                .zip(values)
                .map(|(column, value)| {
                    if value.is_null() {
                        format!("{} IS NULL", quote_ident(column))
                    } else {
                        format!(
                            "{} = {}",
                            quote_ident(column),
                            value.to_sql_literal(dialect)
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join(" AND "),
            RowKey::Rowid(id) => format!("\"rowid\" = {id}"),
        }
    }
}

/// Changes made in the grid and not yet written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingEdits {
    /// Changed cells per existing row.
    pub updates: BTreeMap<RowKey, BTreeMap<String, Value>>,
    /// Rows marked for deletion.
    pub deletes: BTreeSet<RowKey>,
    /// New rows: column to value. Columns left out take their defaults.
    pub inserts: Vec<BTreeMap<String, Value>>,
}

impl PendingEdits {
    /// Nothing is pending.
    pub fn is_empty(&self) -> bool {
        self.updates.values().all(BTreeMap::is_empty)
            && self.deletes.is_empty()
            && self.inserts.is_empty()
    }

    /// Rows touched by the pending edits (updated, deleted or inserted).
    pub fn change_count(&self) -> usize {
        self.updates.len() + self.deletes.len() + self.inserts.len()
    }

    /// The statements that apply the edits, in order: UPDATEs, then DELETEs, then INSERTs.
    /// An updated row that is also deleted gets only the DELETE. Statements carry no trailing
    /// semicolon.
    pub fn to_sql(&self, table: &str, dialect: Dialect) -> Vec<String> {
        let table = quote_ident(table);
        let mut out = Vec::new();
        for (key, changes) in &self.updates {
            if changes.is_empty() || self.deletes.contains(key) {
                continue;
            }
            let assignments: Vec<String> = changes
                .iter()
                .map(|(column, value)| {
                    format!(
                        "{} = {}",
                        quote_ident(column),
                        value.to_sql_literal(dialect)
                    )
                })
                .collect();
            out.push(format!(
                "UPDATE {table} SET {} WHERE {}",
                assignments.join(", "),
                key.predicate(dialect)
            ));
        }
        for key in &self.deletes {
            out.push(format!(
                "DELETE FROM {table} WHERE {}",
                key.predicate(dialect)
            ));
        }
        for row in &self.inserts {
            if row.is_empty() {
                out.push(format!("INSERT INTO {table} DEFAULT VALUES"));
                continue;
            }
            let columns: Vec<String> = row.keys().map(|c| quote_ident(c)).collect();
            let values: Vec<String> = row.values().map(|v| v.to_sql_literal(dialect)).collect();
            out.push(format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                columns.join(", "),
                values.join(", ")
            ));
        }
        out
    }
}

/// Where the key of an editable result comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditTarget {
    /// The table the rows are written to.
    pub table: String,
    /// How a row is identified.
    pub key: EditKey,
}

/// The key of an editable result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditKey {
    /// Primary key columns, each with its index in the result.
    Pk(Vec<KeyColumn>),
    /// The rowid, at this index in the result.
    Rowid(usize),
}

/// One primary key column of a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyColumn {
    /// Column name in the table.
    pub name: String,
    /// Index of the column in the result.
    pub index: usize,
}

impl EditTarget {
    /// The key of `row` (values in result order), or `None` if a key value is missing.
    pub fn row_key(&self, row: &[Value]) -> Option<RowKey> {
        match &self.key {
            EditKey::Pk(columns) => {
                let values = columns
                    .iter()
                    .map(|c| row.get(c.index).cloned())
                    .collect::<Option<Vec<_>>>()?;
                Some(RowKey::Pk {
                    columns: columns.iter().map(|c| c.name.clone()).collect(),
                    values,
                })
            }
            EditKey::Rowid(index) => match row.get(*index)? {
                Value::Integer(id) => Some(RowKey::Rowid(*id)),
                _ => None,
            },
        }
    }
}

/// Decides whether a result can be edited: every column comes from one base table, and the
/// result carries that table's primary key (or its rowid). Joins, expressions, aggregates and
/// views are not editable.
pub fn editable(columns: &[ColumnMeta], schema: &Schema) -> Option<EditTarget> {
    let table_name = columns.first()?.table.as_deref()?;
    let all_from_table = columns.iter().all(|c| {
        c.table
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(table_name))
            && c.origin_column.is_some()
    });
    if !all_from_table {
        return None;
    }
    let table = schema.table(table_name)?;
    if table.kind != TableKind::Table {
        return None;
    }
    let origin_index = |name: &str| {
        columns.iter().position(|c| {
            c.origin_column
                .as_deref()
                .is_some_and(|origin| origin.eq_ignore_ascii_case(name))
        })
    };

    let pk = table.primary_key();
    if !pk.is_empty() {
        let key: Option<Vec<KeyColumn>> = pk
            .iter()
            .map(|c| {
                origin_index(&c.name).map(|index| KeyColumn {
                    name: c.name.clone(),
                    index,
                })
            })
            .collect();
        if let Some(key) = key {
            return Some(EditTarget {
                table: table.name.clone(),
                key: EditKey::Pk(key),
            });
        }
    }
    ROWID_NAMES
        .iter()
        .find_map(|name| origin_index(name))
        .map(|index| EditTarget {
            table: table.name.clone(),
            key: EditKey::Rowid(index),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, OpenOptions, SqliteDb};
    use crate::demo;

    fn sqlite() -> Dialect {
        Dialect::Sqlite
    }

    #[test]
    fn statements_for_each_kind_of_edit() {
        let mut edits = PendingEdits::default();
        let key = RowKey::Pk {
            columns: vec!["id".into()],
            values: vec![Value::Integer(7)],
        };
        edits
            .updates
            .entry(key.clone())
            .or_default()
            .insert("title".into(), Value::Text("it's \"x\"".into()));
        edits.deletes.insert(RowKey::Rowid(3));
        let mut row = BTreeMap::new();
        row.insert("title".to_string(), Value::Text("new".into()));
        row.insert("state".to_string(), Value::Null);
        edits.inserts.push(row);
        edits.inserts.push(BTreeMap::new());
        let sql = edits.to_sql("iss\"ues", sqlite());
        assert_eq!(
            sql,
            vec![
                "UPDATE \"iss\"\"ues\" SET \"title\" = 'it''s \"x\"' WHERE \"id\" = 7".to_string(),
                "DELETE FROM \"iss\"\"ues\" WHERE \"rowid\" = 3".to_string(),
                "INSERT INTO \"iss\"\"ues\" (\"state\", \"title\") VALUES (NULL, 'new')"
                    .to_string(),
                "INSERT INTO \"iss\"\"ues\" DEFAULT VALUES".to_string(),
            ]
        );
        assert_eq!(edits.change_count(), 4);
        assert!(!edits.is_empty());
        assert!(PendingEdits::default().is_empty());
    }

    #[test]
    fn updated_then_deleted_row_only_deletes() {
        let key = RowKey::Rowid(1);
        let mut edits = PendingEdits::default();
        edits
            .updates
            .entry(key.clone())
            .or_default()
            .insert("x".into(), Value::Integer(1));
        edits.deletes.insert(key);
        let sql = edits.to_sql("t", sqlite());
        assert_eq!(
            sql,
            vec!["DELETE FROM \"t\" WHERE \"rowid\" = 1".to_string()]
        );
    }

    #[test]
    fn null_key_values_use_is_null() {
        let key = RowKey::Pk {
            columns: vec!["a".into(), "b".into()],
            values: vec![Value::Null, Value::Text("k".into())],
        };
        let mut edits = PendingEdits::default();
        edits.deletes.insert(key);
        assert_eq!(
            edits.to_sql("t", sqlite()),
            vec!["DELETE FROM \"t\" WHERE \"a\" IS NULL AND \"b\" = 'k'".to_string()]
        );
    }

    fn columns_of(db: &mut SqliteDb, sql: &str) -> Vec<ColumnMeta> {
        let mut cursor = db.open_query(sql).unwrap();
        cursor.next_page(1).unwrap().columns
    }

    #[test]
    fn editable_detection() {
        let path = crate::testutil::temp_path("editable");
        demo::populate_sqlite(&path).unwrap();
        let mut db = SqliteDb::open(&path, OpenOptions::default()).unwrap();
        let schema = db.schema().unwrap();

        let cols = columns_of(&mut db, "SELECT id, name, email FROM users");
        let target = editable(&cols, &schema).unwrap();
        assert_eq!(target.table, "users");
        assert_eq!(
            target.key,
            EditKey::Pk(vec![KeyColumn {
                name: "id".into(),
                index: 0
            }])
        );

        let aliased = columns_of(&mut db, "SELECT id AS key, name FROM users");
        assert!(editable(&aliased, &schema).is_some());

        let no_key = columns_of(&mut db, "SELECT name FROM users");
        assert!(editable(&no_key, &schema).is_none());

        let join = columns_of(
            &mut db,
            "SELECT i.id, u.name FROM issues i JOIN users u ON u.name = i.assignee",
        );
        assert!(editable(&join, &schema).is_none());

        let agg = columns_of(
            &mut db,
            "SELECT state, count(*) AS n FROM issues GROUP BY state",
        );
        assert!(editable(&agg, &schema).is_none());

        let expr = columns_of(&mut db, "SELECT id, upper(title) FROM issues");
        assert!(editable(&expr, &schema).is_none());

        let commits = columns_of(&mut db, "SELECT hash, message FROM commits");
        let target = editable(&commits, &schema).unwrap();
        assert_eq!(target.table, "commits");
        assert!(matches!(target.key, EditKey::Pk(ref k) if k[0].name == "hash"));

        // Without a primary key the rowid is the key, when it is selected.
        db.execute("CREATE TABLE plain(a, b)").unwrap();
        db.commit().unwrap();
        let schema = db.schema().unwrap();
        let no_rowid = columns_of(&mut db, "SELECT a FROM plain");
        assert!(editable(&no_rowid, &schema).is_none());
        let with_rowid = columns_of(&mut db, "SELECT rowid, a FROM plain");
        let target = editable(&with_rowid, &schema).unwrap();
        assert_eq!(target.key, EditKey::Rowid(0));

        crate::testutil::remove(&path);
    }

    #[test]
    fn edits_round_trip_through_the_database() {
        let path = crate::testutil::temp_path("roundtrip");
        demo::populate_sqlite(&path).unwrap();
        let mut db = SqliteDb::open(&path, OpenOptions::default()).unwrap();
        let schema = db.schema().unwrap();

        let join = columns_of(
            &mut db,
            "SELECT i.id, i.title, u.name FROM issues i JOIN users u ON u.name = i.assignee",
        );
        assert!(editable(&join, &schema).is_none());
        let cols = columns_of(&mut db, "SELECT id, title, state FROM issues");
        let target = editable(&cols, &schema).unwrap();

        let mut edits = PendingEdits::default();
        let key = target
            .row_key(&[Value::Integer(1), Value::Null, Value::Null])
            .unwrap();
        edits
            .updates
            .entry(key)
            .or_default()
            .insert("state".into(), Value::Text("closed".into()));
        let key = target
            .row_key(&[Value::Integer(2), Value::Null, Value::Null])
            .unwrap();
        edits.deletes.insert(key);
        let mut row = BTreeMap::new();
        row.insert("id".to_string(), Value::Integer(9001));
        row.insert("title".to_string(), Value::Text("added by test".into()));
        edits.inserts.push(row);

        for sql in edits.to_sql(&target.table, Dialect::Sqlite) {
            db.execute(&sql).unwrap();
        }
        db.commit().unwrap();

        let mut cursor = db
            .open_query("SELECT id, title, state FROM issues WHERE id IN (1, 2, 9001) ORDER BY id")
            .unwrap();
        let page = cursor.next_page(10).unwrap();
        assert_eq!(page.rows.len(), 2, "row 2 was deleted");
        assert_eq!(page.rows[0][2], Value::Text("closed".into()));
        assert_eq!(page.rows[1][0], Value::Integer(9001));
        assert_eq!(page.rows[1][1], Value::Text("added by test".into()));
        assert_eq!(
            page.rows[1][2],
            Value::Text("open".into()),
            "default applies to omitted columns"
        );
        drop(cursor);
        crate::testutil::remove(&path);
    }
}
