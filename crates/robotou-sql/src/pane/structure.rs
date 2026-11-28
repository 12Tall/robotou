//! The structure view of a table as text sections: columns, indexes, foreign keys, incoming
//! links, checks and the CREATE statement. Read-only; the lines are built from the schema only.

use crate::schema::{ForeignKey, Schema, Table, TableKind};

/// How a line of a document is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    /// A section title.
    Heading,
    /// Ordinary text.
    Text,
    /// A column header or a note.
    Muted,
    /// SQL: drawn with the SQL highlighting.
    Sql,
}

/// One line of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocLine {
    pub kind: DocKind,
    pub text: String,
}

impl DocLine {
    fn new(kind: DocKind, text: impl Into<String>) -> DocLine {
        DocLine {
            kind,
            text: text.into(),
        }
    }
}

/// The lines of the structure view of `table` in `schema`.
pub fn lines(schema: &Schema, table: &Table) -> Vec<DocLine> {
    let mut out = Vec::new();
    let kind = match table.kind {
        TableKind::Table => "table",
        TableKind::View => "view",
    };
    let rows = table
        .row_count
        .map_or(String::new(), |n| format!(" · {n} rows"));
    out.push(DocLine::new(
        DocKind::Heading,
        format!("{} ({kind}{rows})", table.name),
    ));
    out.push(DocLine::new(DocKind::Text, ""));

    section(&mut out, "Columns");
    if table.columns.is_empty() {
        out.push(DocLine::new(DocKind::Text, "  none"));
    } else {
        let rows: Vec<Vec<String>> = table
            .columns
            .iter()
            .map(|c| {
                vec![
                    c.name.clone(),
                    c.decl_type.clone(),
                    if c.not_null { "NOT NULL" } else { "" }.to_string(),
                    c.default.clone().unwrap_or_default(),
                    if c.pk_position > 0 {
                        format!("PK {}", c.pk_position)
                    } else {
                        String::new()
                    },
                ]
            })
            .collect();
        grid(&mut out, &["name", "type", "null", "default", "key"], &rows);
    }
    out.push(DocLine::new(DocKind::Text, ""));

    section(&mut out, "Indexes");
    if table.indexes.is_empty() {
        out.push(DocLine::new(DocKind::Text, "  none"));
    } else {
        let rows: Vec<Vec<String>> = table
            .indexes
            .iter()
            .map(|i| {
                vec![
                    i.name.clone(),
                    format!("({})", i.columns.join(", ")),
                    if i.unique { "unique" } else { "" }.to_string(),
                ]
            })
            .collect();
        grid(&mut out, &["name", "columns", ""], &rows);
    }
    out.push(DocLine::new(DocKind::Text, ""));

    section(&mut out, "Foreign keys");
    if table.foreign_keys.is_empty() {
        out.push(DocLine::new(DocKind::Text, "  none"));
    }
    for fk in &table.foreign_keys {
        out.push(DocLine::new(
            DocKind::Text,
            format!("  {}", fk_text(fk, &table.name)),
        ));
    }
    out.push(DocLine::new(DocKind::Text, ""));

    section(&mut out, "Incoming links");
    let incoming = schema.incoming_links(&table.name);
    if incoming.is_empty() {
        out.push(DocLine::new(DocKind::Text, "  none"));
    }
    for (other, fk) in incoming {
        out.push(DocLine::new(
            DocKind::Text,
            format!("  {}", fk_text(fk, &other.name)),
        ));
    }
    out.push(DocLine::new(DocKind::Text, ""));

    section(&mut out, "Checks");
    if table.checks.is_empty() {
        out.push(DocLine::new(DocKind::Text, "  none"));
    }
    for check in &table.checks {
        out.push(DocLine::new(DocKind::Text, format!("  CHECK ({check})")));
    }
    out.push(DocLine::new(DocKind::Text, ""));

    section(&mut out, "CREATE statement");
    match &table.sql {
        Some(sql) => {
            for line in sql.lines() {
                out.push(DocLine::new(DocKind::Sql, format!("  {line}")));
            }
        }
        None => out.push(DocLine::new(DocKind::Text, "  not available")),
    }
    out
}

/// `from(cols) → to(ref cols) ON UPDATE x ON DELETE y`, where `from` is `owner` (the table
/// holding the key) and `to` the table it references.
fn fk_text(fk: &ForeignKey, owner: &str) -> String {
    format!(
        "{owner}({}) → {}({})   ON UPDATE {}   ON DELETE {}",
        fk.columns.join(", "),
        fk.ref_table,
        fk.ref_columns.join(", "),
        fk.on_update,
        fk.on_delete
    )
}

fn section(out: &mut Vec<DocLine>, title: &str) {
    out.push(DocLine::new(DocKind::Heading, title.to_string()));
}

/// Aligned rows under `headers`; a header is left out when its name is empty.
fn grid(out: &mut Vec<DocLine>, headers: &[&str], rows: &[Vec<String>]) {
    let widths: Vec<usize> = (0..headers.len())
        .map(|i| {
            rows.iter()
                .map(|r| r[i].chars().count())
                .chain(std::iter::once(headers[i].chars().count()))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: Vec<&str>| {
        let text: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}", width = *width))
            .collect();
        format!("  {}", text.join("  ").trim_end())
    };
    out.push(DocLine::new(DocKind::Muted, line(headers.to_vec())));
    for row in rows {
        out.push(DocLine::new(
            DocKind::Text,
            line(row.iter().map(String::as_str).collect()),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, OpenOptions, SqliteDb};
    use crate::demo;

    #[test]
    fn issues_lists_every_section_with_the_keys_and_the_check() {
        let path = crate::testutil::temp_path("structure");
        demo::populate_sqlite(&path).unwrap();
        let mut db = SqliteDb::open(&path, OpenOptions::default()).unwrap();
        let schema = db.schema().unwrap();
        let text: Vec<String> = lines(&schema, schema.table("issues").unwrap())
            .into_iter()
            .map(|l| l.text)
            .collect();
        let joined = text.join("\n");
        for section in [
            "Columns",
            "Indexes",
            "Foreign keys",
            "Incoming links",
            "Checks",
            "CREATE statement",
        ] {
            assert!(joined.contains(section), "{section}");
        }
        assert!(joined.contains("issues_state"));
        assert!(joined.contains("ON DELETE SET NULL"), "{joined}");
        assert!(joined.contains("users(name)"), "{joined}");
        assert!(joined.contains("CHECK ("), "{joined}");
        crate::testutil::remove(&path);
    }

    #[test]
    fn the_users_table_shows_its_unique_indexes_and_incoming_links() {
        let path = crate::testutil::temp_path("structure_users");
        demo::populate_sqlite(&path).unwrap();
        let mut db = SqliteDb::open(&path, OpenOptions::default()).unwrap();
        let schema = db.schema().unwrap();
        let text: Vec<String> = lines(&schema, schema.table("users").unwrap())
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert!(text.iter().any(|l| l.contains("unique")), "{text:?}");
        assert!(
            text.iter().any(|l| l.contains("issues(assignee)")),
            "incoming link from issues: {text:?}"
        );
        crate::testutil::remove(&path);
    }
}
