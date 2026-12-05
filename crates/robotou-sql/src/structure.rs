//! The structure of one table or view: columns, indexes, foreign keys, the foreign keys of other
//! tables that point at it, triggers, CHECK constraints and the CREATE statement. Ported from
//! draft PR #8 (`schema.rs`, `pane/structure.rs`).
//!
//! It is one read-only `SELECT` over SQLite's `pragma_*` table-valued functions ([`query`]), so
//! it runs on the worker like any statement (cancellable, logged), and gives rows of
//! `section | name | definition`. [`finish`] then adds what SQL cannot give: the CHECK clauses
//! (read from the CREATE statement) and the CREATE statement one line per row. #8 also counted
//! the rows; that is a full scan, so it is left to the user.

use anyhow::{bail, Result};
use robotou_core::t;

use crate::{split, Cell, QueryResult};

/// Sections, in the order they are shown.
pub const COLUMN: &str = "column";
pub const INDEX: &str = "index";
/// A foreign key of this table: `name` is the table it references.
pub const REFERENCES: &str = "references";
/// A foreign key of another table, `name`, that references this one.
pub const REFERENCED_BY: &str = "referenced by";
pub const TRIGGER: &str = "trigger";
pub const CHECK: &str = "check";
pub const CREATE: &str = "create";

/// `table` as an SQL string literal.
fn literal(table: &str) -> String {
    format!("'{}'", table.replace('\'', "''"))
}

/// The statement that lists `table`'s structure.
pub fn query(table: &str) -> String {
    let t = literal(table);
    format!(
        r#"SELECT section, name, definition FROM (
  SELECT 1 AS o, cid AS k, '{COLUMN}' AS section, name,
    trim(type
      || CASE WHEN "notnull" THEN ' NOT NULL' ELSE '' END
      || CASE WHEN dflt_value IS NOT NULL THEN ' DEFAULT ' || dflt_value ELSE '' END
      || CASE WHEN pk > 0 THEN ' PRIMARY KEY' || CASE WHEN (SELECT count(*) FROM pragma_table_xinfo({t}) WHERE pk > 0) > 1 THEN ' (' || pk || ')' ELSE '' END ELSE '' END
      || CASE WHEN hidden IN (2, 3) THEN ' GENERATED' ELSE '' END) AS definition
  FROM pragma_table_xinfo({t})
  UNION ALL
  SELECT 2, seq, '{INDEX}', il.name,
    CASE WHEN il."unique" THEN 'UNIQUE ' ELSE '' END || '('
      || (SELECT group_concat(n, ', ') FROM (SELECT coalesce(ii.name, '(expression)') AS n FROM pragma_index_info(il.name) AS ii ORDER BY ii.seqno))
      || ')' || CASE il.origin WHEN 'pk' THEN ' primary key' WHEN 'u' THEN ' unique constraint' ELSE '' END
      || CASE WHEN il.partial THEN ' partial' ELSE '' END
  FROM pragma_index_list({t}) AS il
  UNION ALL
  SELECT 3, id, '{REFERENCES}', "table",
    '(' || group_concat("from", ', ') || ') -> (' || coalesce(group_concat("to", ', '), 'primary key')
      || ') ON UPDATE ' || on_update || ' ON DELETE ' || on_delete
  FROM (SELECT * FROM pragma_foreign_key_list({t}) ORDER BY id, seq)
  GROUP BY id
  UNION ALL
  SELECT 4, 0, '{REFERENCED_BY}', s.name,
    '(' || group_concat(f."from", ', ') || ') -> (' || coalesce(group_concat(f."to", ', '), 'primary key')
      || ') ON UPDATE ' || f.on_update || ' ON DELETE ' || f.on_delete
  FROM sqlite_schema AS s, pragma_foreign_key_list(s.name) AS f
  WHERE s.type = 'table' AND f."table" = {t} COLLATE NOCASE
  GROUP BY s.name, f.id
  UNION ALL
  SELECT 5, 0, '{TRIGGER}', name, sql FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = {t} COLLATE NOCASE
  UNION ALL
  SELECT 7, 0, '{CREATE}', name, sql FROM sqlite_schema WHERE type IN ('table', 'view') AND name = {t} COLLATE NOCASE
) ORDER BY o, k, name"#
    )
}

fn text(text: impl Into<String>) -> Cell {
    Cell::Text {
        text: text.into(),
        truncated: false,
    }
}

fn cell_text(cell: &Cell) -> Option<&str> {
    match cell {
        Cell::Text { text, .. } => Some(text),
        _ => None,
    }
}

/// [`query`]'s result as the structure view: CHECK clauses added before the CREATE statement,
/// which is split into one row per line. Fails when there is no such table or view.
pub fn finish(table: &str, mut result: QueryResult) -> Result<QueryResult> {
    let create_at = result
        .rows
        .iter()
        .position(|row| row.first().and_then(cell_text) == Some(CREATE));
    let Some(create_at) = create_at else {
        bail!("{}", t!("no table or view named {table}", table));
    };
    let mut create = result.rows.split_off(create_at);
    let row = create.swap_remove(0);
    let name = row[1].clone();
    let (sql, cut) = match &row[2] {
        Cell::Text { text, truncated } => (text.clone(), *truncated),
        _ => (String::new(), false),
    };
    // A cut statement may have lost a CHECK clause; the rows say so with the `…` below.
    for check in split::check_clauses(&sql) {
        result.rows.push(vec![
            text(CHECK),
            name.clone(),
            text(format!("CHECK ({check})")),
        ]);
    }
    let lines: Vec<&str> = sql.lines().collect();
    let last = lines.len().saturating_sub(1);
    for (i, line) in lines.into_iter().enumerate() {
        result.rows.push(vec![
            text(CREATE),
            name.clone(),
            Cell::Text {
                text: line.to_string(),
                truncated: cut && i == last,
            },
        ]);
    }
    Ok(result)
}
