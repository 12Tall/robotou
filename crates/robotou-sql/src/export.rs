//! Result pages to text: CSV (RFC 4180), JSON, Markdown tables and SQL INSERT statements.

use std::fmt::Write as _;

use crate::db::{ColumnMeta, Dialect};
use crate::edits::quote_ident;
use crate::value::Value;

/// CSV with a header line. Records end with CRLF as RFC 4180 asks; NULL is an empty field.
pub fn to_csv(columns: &[ColumnMeta], rows: &[Vec<Value>]) -> String {
    let mut out = String::new();
    let header: Vec<String> = columns
        .iter()
        .map(|c| Value::Text(c.name.clone()).to_csv_field())
        .collect();
    push_record(&mut out, &header);
    for row in rows {
        let fields: Vec<String> = row.iter().map(Value::to_csv_field).collect();
        push_record(&mut out, &fields);
    }
    out
}

fn push_record(out: &mut String, fields: &[String]) {
    out.push_str(&fields.join(","));
    out.push_str("\r\n");
}

/// A JSON array of objects keyed by column name, pretty printed. A repeated column name keeps
/// the last value.
pub fn to_json(columns: &[ColumnMeta], rows: &[Vec<Value>]) -> String {
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let object: serde_json::Map<String, serde_json::Value> = columns
                .iter()
                .zip(row)
                .map(|(column, value)| (column.name.clone(), value.to_json()))
                .collect();
            serde_json::Value::Object(object)
        })
        .collect();
    serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_string())
}

/// A GitHub-style Markdown table. Pipes are escaped and line breaks flattened, so each row is
/// one line.
pub fn to_markdown(columns: &[ColumnMeta], rows: &[Vec<Value>]) -> String {
    let mut out = String::new();
    let header: Vec<String> = columns.iter().map(|c| markdown_cell(&c.name)).collect();
    push_markdown_line(&mut out, &header);
    let rule: Vec<String> = columns.iter().map(|_| "---".to_string()).collect();
    push_markdown_line(&mut out, &rule);
    for row in rows {
        let cells: Vec<String> = row.iter().map(|v| markdown_cell(&v.display())).collect();
        push_markdown_line(&mut out, &cells);
    }
    out
}

fn push_markdown_line(out: &mut String, cells: &[String]) {
    let _ = writeln!(out, "| {} |", cells.join(" | "));
}

fn markdown_cell(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
}

/// One `INSERT INTO table (…) VALUES (…);` per row, using the dialect's literals.
pub fn to_sql_inserts(
    table: &str,
    columns: &[ColumnMeta],
    rows: &[Vec<Value>],
    dialect: Dialect,
) -> String {
    let names: Vec<String> = columns.iter().map(|c| quote_ident(&c.name)).collect();
    let mut out = String::new();
    for row in rows {
        let values: Vec<String> = row.iter().map(|v| v.to_sql_literal(dialect)).collect();
        let _ = writeln!(
            out,
            "INSERT INTO {} ({}) VALUES ({});",
            quote_ident(table),
            names.join(", "),
            values.join(", ")
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(names: &[&str]) -> Vec<ColumnMeta> {
        names
            .iter()
            .map(|n| ColumnMeta {
                name: n.to_string(),
                decl_type: None,
                table: None,
                origin_column: None,
            })
            .collect()
    }

    fn sample() -> Vec<Vec<Value>> {
        vec![
            vec![
                Value::Integer(1),
                Value::Text("a, \"b\"".into()),
                Value::Null,
            ],
            vec![
                Value::Integer(2),
                Value::Text("line\nbreak".into()),
                Value::Real(1.5),
            ],
        ]
    }

    #[test]
    fn csv_is_rfc4180() {
        let out = to_csv(&cols(&["id", "name", "x"]), &sample());
        assert_eq!(
            out,
            "id,name,x\r\n1,\"a, \"\"b\"\"\",\r\n2,\"line\nbreak\",1.5\r\n"
        );
    }

    #[test]
    fn json_is_an_array_of_objects() {
        let out = to_json(&cols(&["id", "name", "x"]), &sample());
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed[0]["name"], "a, \"b\"");
        assert!(parsed[0]["x"].is_null());
        assert_eq!(parsed[1]["x"], 1.5);
        assert_eq!(parsed.as_array().unwrap().len(), 2);
        assert_eq!(to_json(&cols(&["a"]), &[]), "[]");
    }

    #[test]
    fn markdown_escapes_pipes_and_keeps_rows_on_one_line() {
        let rows = vec![vec![Value::Text("x|y".into()), Value::Text("a\nb".into())]];
        let out = to_markdown(&cols(&["p", "q"]), &rows);
        assert_eq!(out, "| p | q |\n| --- | --- |\n| x\\|y | a b |\n");
    }

    #[test]
    fn sql_inserts_round_trip_values() {
        let out = to_sql_inserts(
            "my table",
            &cols(&["id", "name", "x"]),
            &sample(),
            Dialect::Sqlite,
        );
        assert!(out.starts_with(
            "INSERT INTO \"my table\" (\"id\", \"name\", \"x\") VALUES (1, 'a, \"b\"', NULL);\n"
        ));
        // The newline inside a text literal is kept, so the second statement spans two lines.
        assert!(out.ends_with("VALUES (2, 'line\nbreak', 1.5);\n"));
    }
}
