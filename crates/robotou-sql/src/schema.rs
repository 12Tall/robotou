//! Schema introspection through `sqlite_schema` and the `pragma_*` table-valued functions.

use anyhow::Result;
use rusqlite::Connection;

use crate::edits::quote_ident;
use crate::sqlsplit;

/// Every user table and view of a database.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schema {
    /// Tables first, then views; each group sorted by name. `sqlite_*` internals are skipped.
    pub tables: Vec<Table>,
}

/// A table or a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableKind {
    /// A base table.
    Table,
    /// A view.
    View,
}

/// One table or view with its structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// Name as declared.
    pub name: String,
    /// Table or view.
    pub kind: TableKind,
    /// Columns in declaration order (views too).
    pub columns: Vec<Column>,
    /// Indexes, including the automatic ones behind UNIQUE and PRIMARY KEY constraints.
    pub indexes: Vec<Index>,
    /// Outgoing foreign keys.
    pub foreign_keys: Vec<ForeignKey>,
    /// Expressions of the CHECK constraints, read from the CREATE statement.
    pub checks: Vec<String>,
    /// The CREATE statement as stored.
    pub sql: Option<String>,
    /// `COUNT(*)` for tables; `None` for views.
    pub row_count: Option<u64>,
}

/// One column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    /// Column name.
    pub name: String,
    /// Declared type, empty when none was declared.
    pub decl_type: String,
    /// Declared NOT NULL.
    pub not_null: bool,
    /// Default expression as written (e.g. `'open'`, `CURRENT_DATE`).
    pub default: Option<String>,
    /// 1-based position in the primary key, 0 when not part of it.
    pub pk_position: u32,
}

/// One index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    /// Index name.
    pub name: String,
    /// Indexed columns in order (`(expression)` for expression terms).
    pub columns: Vec<String>,
    /// Declared UNIQUE (also true for UNIQUE constraints).
    pub unique: bool,
}

/// One foreign key constraint, possibly over several columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    /// SQLite's id of the constraint within its table.
    pub id: i64,
    /// Local columns.
    pub columns: Vec<String>,
    /// Referenced table.
    pub ref_table: String,
    /// Referenced columns. Empty when the reference omits them (the primary key is meant).
    pub ref_columns: Vec<String>,
    /// `ON UPDATE` action, e.g. `NO ACTION`, `CASCADE`.
    pub on_update: String,
    /// `ON DELETE` action.
    pub on_delete: String,
}

impl Schema {
    /// The table or view named `name` (case-insensitive).
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    /// Foreign keys of other tables that reference `table`, with the table they belong to.
    pub fn incoming_links(&self, table: &str) -> Vec<(&Table, &ForeignKey)> {
        self.tables
            .iter()
            .flat_map(|t| t.foreign_keys.iter().map(move |fk| (t, fk)))
            .filter(|(_, fk)| fk.ref_table.eq_ignore_ascii_case(table))
            .collect()
    }
}

impl Table {
    /// Primary key columns in key order.
    pub fn primary_key(&self) -> Vec<&Column> {
        let mut pk: Vec<&Column> = self.columns.iter().filter(|c| c.pk_position > 0).collect();
        pk.sort_by_key(|c| c.pk_position);
        pk
    }
}

/// Reads the whole schema of `conn`.
pub(crate) fn introspect(conn: &Connection) -> Result<Schema> {
    let mut stmt = conn.prepare(
        "SELECT name, type, sql FROM sqlite_schema WHERE type IN ('table', 'view') ORDER BY name",
    )?;
    let entries = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut tables = Vec::new();
    for (name, type_, sql) in entries {
        if name.to_ascii_lowercase().starts_with("sqlite_") {
            continue;
        }
        let kind = if type_ == "view" {
            TableKind::View
        } else {
            TableKind::Table
        };
        let is_table = kind == TableKind::Table;
        let columns = columns(conn, &name)?;
        let indexes = if is_table {
            indexes(conn, &name)?
        } else {
            Vec::new()
        };
        let foreign_keys = if is_table {
            foreign_keys(conn, &name)?
        } else {
            Vec::new()
        };
        let row_count = if is_table {
            let count: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM {}", quote_ident(&name)),
                [],
                |row| row.get(0),
            )?;
            Some(u64::try_from(count).unwrap_or(0))
        } else {
            None
        };
        let checks = sql
            .as_deref()
            .map(sqlsplit::check_clauses)
            .unwrap_or_default();
        tables.push(Table {
            name,
            kind,
            columns,
            indexes,
            foreign_keys,
            checks,
            sql,
            row_count,
        });
    }
    tables.sort_by_key(|t| (t.kind != TableKind::Table, t.name.to_ascii_lowercase()));
    Ok(Schema { tables })
}

fn columns(conn: &Connection, table: &str) -> Result<Vec<Column>> {
    let mut stmt = conn.prepare(
        "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_xinfo(?1) ORDER BY cid",
    )?;
    let rows = stmt.query_map([table], |row| {
        Ok(Column {
            name: row.get(0)?,
            decl_type: row.get(1)?,
            not_null: row.get::<_, i64>(2)? != 0,
            default: row.get(3)?,
            pk_position: u32::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn indexes(conn: &Connection, table: &str) -> Result<Vec<Index>> {
    let mut list =
        conn.prepare("SELECT name, \"unique\" FROM pragma_index_list(?1) ORDER BY seq")?;
    let found = list
        .query_map([table], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(list);

    let mut info = conn.prepare(
        "SELECT COALESCE(name, '(expression)') FROM pragma_index_info(?1) ORDER BY seqno",
    )?;
    let mut out = Vec::with_capacity(found.len());
    for (name, unique) in found {
        let columns = info
            .query_map([&name], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.push(Index {
            name,
            columns,
            unique,
        });
    }
    Ok(out)
}

fn foreign_keys(conn: &Connection, table: &str) -> Result<Vec<ForeignKey>> {
    let mut stmt = conn.prepare(
        "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete \
         FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
    )?;
    let rows = stmt
        .query_map([table], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut out: Vec<ForeignKey> = Vec::new();
    for (id, ref_table, from, to, on_update, on_delete) in rows {
        match out.last_mut() {
            Some(fk) if fk.id == id => {
                fk.columns.push(from);
                fk.ref_columns.extend(to);
            }
            _ => out.push(ForeignKey {
                id,
                columns: vec![from],
                ref_table,
                ref_columns: to.into_iter().collect(),
                on_update,
                on_delete,
            }),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    fn demo_schema() -> Schema {
        let conn = Connection::open_in_memory().unwrap();
        demo::populate(&conn).unwrap();
        introspect(&conn).unwrap()
    }

    #[test]
    fn demo_tables_columns_and_keys() {
        let schema = demo_schema();
        let names: Vec<&str> = schema.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["commits", "issues", "users"]);

        let users = schema.table("USERS").unwrap();
        assert_eq!(users.row_count, Some(40));
        let id = &users.columns[0];
        assert_eq!((id.name.as_str(), id.pk_position), ("id", 1));
        let name = users.columns.iter().find(|c| c.name == "name").unwrap();
        assert!(name.not_null);
        assert_eq!(name.decl_type, "TEXT");
        let created = users.columns.iter().find(|c| c.name == "created").unwrap();
        assert_eq!(created.default.as_deref(), Some("CURRENT_DATE"));
        assert!(users
            .indexes
            .iter()
            .any(|i| i.unique && i.columns == ["name"]));
        assert_eq!(users.primary_key().len(), 1);
    }

    #[test]
    fn demo_foreign_keys_checks_and_incoming_links() {
        let schema = demo_schema();
        let issues = schema.table("issues").unwrap();
        assert_eq!(issues.foreign_keys.len(), 1);
        let fk = &issues.foreign_keys[0];
        assert_eq!(fk.columns, ["assignee"]);
        assert_eq!(fk.ref_table, "users");
        assert_eq!(fk.ref_columns, ["name"]);
        assert_eq!(fk.on_update, "CASCADE");
        assert_eq!(fk.on_delete, "SET NULL");
        assert_eq!(issues.checks, ["state IN ('open', 'closed')"]);
        assert!(issues
            .indexes
            .iter()
            .any(|i| i.name == "issues_state" && !i.unique));

        let commits = schema.table("commits").unwrap();
        let mut checks = commits.checks.clone();
        checks.sort();
        assert_eq!(checks, ["adds >= 0", "dels >= 0"]);
        assert_eq!(commits.foreign_keys[0].on_delete, "RESTRICT");

        let links = schema.incoming_links("users");
        let mut from: Vec<&str> = links.iter().map(|(t, _)| t.name.as_str()).collect();
        from.sort();
        assert_eq!(from, ["commits", "issues"]);
        assert!(schema.incoming_links("issues").is_empty());
    }

    #[test]
    fn composite_foreign_keys_are_grouped_and_views_have_no_counts() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE p(a INTEGER, b INTEGER, PRIMARY KEY(a, b));
             CREATE TABLE c(x INTEGER, y INTEGER, FOREIGN KEY(x, y) REFERENCES p(a, b));
             CREATE VIEW v AS SELECT * FROM p;",
        )
        .unwrap();
        let schema = introspect(&conn).unwrap();
        let c = schema.table("c").unwrap();
        assert_eq!(c.foreign_keys.len(), 1);
        assert_eq!(c.foreign_keys[0].columns, ["x", "y"]);
        assert_eq!(c.foreign_keys[0].ref_columns, ["a", "b"]);
        let p = schema.table("p").unwrap();
        assert_eq!(
            p.primary_key()
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        let v = schema.table("v").unwrap();
        assert_eq!(v.kind, TableKind::View);
        assert_eq!(v.row_count, None);
        assert_eq!(v.columns.len(), 2);
        // Views sort after tables.
        assert_eq!(schema.tables.last().unwrap().name, "v");
    }

    #[test]
    fn implicit_reference_has_no_ref_columns_and_sqlite_tables_are_hidden() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(pid INTEGER REFERENCES parent);
             CREATE TABLE auto_inc(id INTEGER PRIMARY KEY AUTOINCREMENT);",
        )
        .unwrap();
        let schema = introspect(&conn).unwrap();
        let child = schema.table("child").unwrap();
        assert!(child.foreign_keys[0].ref_columns.is_empty());
        assert!(schema.tables.iter().all(|t| !t.name.starts_with("sqlite_")));
        assert!(child.sql.as_deref().unwrap().contains("REFERENCES"));
    }
}
