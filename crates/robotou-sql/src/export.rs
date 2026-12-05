//! Results as text: a Markdown table for the agent (`sql_query`, `@sql`), and CSV, JSON,
//! Markdown and SQL `INSERT` copies of the user's result (`sql copy`, `sql export`).
//!
//! A result holds at most [`MAX_CELL_BYTES`](crate::MAX_CELL_BYTES) of each text value and only
//! the size of a blob, so those cells cannot be exported exactly. [`export`] counts them, and
//! refuses `INSERT`s that would write them, since running those would store wrong data.

use std::fmt::Write as _;

use anyhow::{bail, Result};
use robotou_core::t;

use crate::{Cell, QueryResult};

/// A cell as Markdown table text: `NULL`, numbers, text (with `|` escaped and line breaks as
/// spaces, `…` when it was cut), or `<blob N bytes>`.
fn cell_text(cell: &Cell) -> String {
    match cell {
        Cell::Null => "NULL".into(),
        Cell::Integer(n) => n.to_string(),
        Cell::Real(n) => n.to_string(),
        Cell::Text { text, truncated } => {
            let mut text = text.replace('|', "\\|").replace(['\r', '\n'], " ");
            if *truncated {
                text.push('…');
            }
            text
        }
        Cell::Blob { bytes } => format!("<blob {bytes} bytes>"),
    }
}

/// The header, rule and first `max_rows` rows of a Markdown table.
fn markdown_table(result: &QueryResult, max_rows: usize) -> String {
    let header: Vec<String> = result
        .columns
        .iter()
        .map(|c| c.replace('|', "\\|").replace(['\r', '\n'], " "))
        .collect();
    let mut out = format!(
        "| {} |\n|{}|\n",
        header.join(" | "),
        vec![" --- "; header.len()].join("|")
    );
    for row in result.rows.iter().take(max_rows) {
        let cells: Vec<String> = row.iter().map(cell_text).collect();
        let _ = writeln!(out, "| {} |", cells.join(" | "));
    }
    out
}

/// The first `max_rows` rows of `result` as a Markdown table, then a line saying how many rows
/// were left out (or that the result was cut off). A statement without columns gives
/// `N rows changed`.
pub fn markdown(result: &QueryResult, max_rows: usize) -> String {
    if result.columns.is_empty() {
        return format!("{} rows changed", result.affected_rows);
    }
    let mut out = markdown_table(result, max_rows);
    let shown = result.rows.len().min(max_rows);
    let left = result.rows.len() - shown;
    if result.truncated {
        out.push_str(&format!(
            "\n{shown} rows shown; the result has more (cut off)\n"
        ));
    } else if left > 0 {
        out.push_str(&format!("\n{shown} rows shown; {left} more not shown\n"));
    } else {
        out.push_str(&format!("\n{shown} rows\n"));
    }
    out
}

/// The formats a result can be copied or exported in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// RFC 4180: a header line, CRLF line ends, NULL as an empty field.
    Csv,
    /// An array of objects keyed by column name.
    Json,
    /// A GitHub-style table.
    Markdown,
    /// One `INSERT INTO table (…) VALUES (…);` per row.
    Inserts,
}

impl Format {
    /// `csv`, `json`, `md` / `markdown`, or `sql` / `insert` / `inserts`.
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "csv" => Some(Self::Csv),
            "json" => Some(Self::Json),
            "md" | "markdown" => Some(Self::Markdown),
            "sql" | "insert" | "inserts" => Some(Self::Inserts),
            _ => None,
        }
    }

    /// What the format is called in messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Json => "JSON",
            Self::Markdown => "Markdown",
            Self::Inserts => "SQL INSERTs",
        }
    }
}

/// A result as text in one format, and what could not be written exactly.
#[derive(Debug)]
pub struct Export {
    pub text: String,
    /// Rows written: all the result holds.
    pub rows: usize,
    /// Text cells that were cut and blobs (only their size is held), written as placeholders.
    pub inexact_cells: usize,
    /// The query returned more rows than the result kept; they are not in `text`.
    pub more_rows: bool,
}

impl Export {
    /// A short account for the status line: `12 rows as CSV`, plus what is missing.
    pub fn summary(&self, format: Format) -> String {
        let mut out = t!(
            "{n} rows as {format}",
            n = self.rows,
            format = format.label()
        );
        if self.more_rows {
            out.push_str(&format!(
                "; {}",
                t!("the query had more rows, which are not included")
            ));
        }
        if self.inexact_cells > 0 {
            let _ = write!(
                out,
                "; {}",
                t!(
                    "{n} cut text or blob cells written as placeholders",
                    n = self.inexact_cells
                )
            );
        }
        out
    }
}

/// Text cells that were cut, and blobs: the cells an export cannot write exactly.
fn inexact(cell: &Cell) -> bool {
    matches!(
        cell,
        Cell::Text {
            truncated: true,
            ..
        } | Cell::Blob { .. }
    )
}

/// `result` as `format`. `table` names the table of `INSERT`s (quoted as an identifier). Fails
/// when the statement returned no columns, and for `INSERT`s when a cell cannot be written
/// exactly.
pub fn export(result: &QueryResult, format: Format, table: &str) -> Result<Export> {
    if result.columns.is_empty() {
        bail!("{}", t!("the last statement returned no rows to copy"));
    }
    let inexact_cells = result.rows.iter().flatten().filter(|c| inexact(c)).count();
    if format == Format::Inserts && inexact_cells > 0 {
        bail!(
            "{inexact_cells} cells hold cut text or blobs (results keep {} bytes of text and only a blob's size), so INSERTs would store wrong data",
            crate::MAX_CELL_BYTES
        );
    }
    let text = match format {
        Format::Csv => csv(result),
        Format::Json => json(result),
        Format::Markdown => markdown_table(result, usize::MAX),
        Format::Inserts => inserts(result, table),
    };
    Ok(Export {
        text,
        rows: result.rows.len(),
        inexact_cells,
        more_rows: result.truncated,
    })
}

/// A real as text that reads back as a real: `1.0`, not `1`.
fn real(n: f64) -> String {
    format!("{n:?}")
}

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

fn csv(result: &QueryResult) -> String {
    let mut out = String::new();
    let mut record = |fields: Vec<String>| {
        out.push_str(&fields.join(","));
        out.push_str("\r\n");
    };
    record(result.columns.iter().map(|c| csv_field(c)).collect());
    for row in &result.rows {
        record(
            row.iter()
                .map(|cell| match cell {
                    Cell::Null => String::new(),
                    Cell::Integer(n) => n.to_string(),
                    Cell::Real(n) => real(*n),
                    Cell::Text { text, truncated } => {
                        csv_field(&format!("{text}{}", if *truncated { "…" } else { "" }))
                    }
                    Cell::Blob { bytes } => format!("<blob {bytes} bytes>"),
                })
                .collect(),
        );
    }
    out
}

fn json(result: &QueryResult) -> String {
    use serde_json::Value;
    let items: Vec<Value> = result
        .rows
        .iter()
        .map(|row| {
            let object: serde_json::Map<String, Value> = result
                .columns
                .iter()
                .zip(row)
                .map(|(column, cell)| {
                    let value = match cell {
                        Cell::Null => Value::Null,
                        Cell::Integer(n) => Value::from(*n),
                        // Infinity and NaN have no JSON form.
                        Cell::Real(n) => {
                            serde_json::Number::from_f64(*n).map_or(Value::Null, Value::Number)
                        }
                        Cell::Text { text, truncated } => {
                            Value::String(format!("{text}{}", if *truncated { "…" } else { "" }))
                        }
                        Cell::Blob { bytes } => Value::String(format!("<blob {bytes} bytes>")),
                    };
                    (column.clone(), value)
                })
                .collect();
            Value::Object(object)
        })
        .collect();
    let mut out = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into());
    out.push('\n');
    out
}

/// `name` as an SQL identifier.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `cell` as an SQL literal that gives the same value back, or `None` when the result does not
/// hold the value exactly (cut text, blobs).
pub(crate) fn literal(cell: &Cell) -> Option<String> {
    Some(match cell {
        Cell::Null => "NULL".into(),
        Cell::Integer(n) => n.to_string(),
        Cell::Real(n) if n.is_nan() => "NULL".into(),
        Cell::Real(n) if n.is_infinite() => if *n > 0.0 { "9e999" } else { "-9e999" }.into(),
        Cell::Real(n) => real(*n),
        Cell::Text {
            text,
            truncated: false,
        } => format!("'{}'", text.replace('\'', "''")),
        Cell::Text { .. } | Cell::Blob { .. } => return None,
    })
}

/// Exact cells only (checked by [`export`]).
fn inserts(result: &QueryResult, table: &str) -> String {
    let names: Vec<String> = result.columns.iter().map(|c| quote_ident(c)).collect();
    let mut out = String::new();
    for row in &result.rows {
        let values: Vec<String> = row
            .iter()
            .map(|cell| literal(cell).expect("export refuses inexact cells in INSERTs"))
            .collect();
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
