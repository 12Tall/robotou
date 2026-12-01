//! Results as text for other tools: a Markdown table for the agent (`sql_query`, `@sql`).
//! CSV, JSON and SQL `INSERT` exports belong here too when they are ported (see
//! `docs/milestones/m6-sql-port.md`).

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

/// The first `max_rows` rows of `result` as a Markdown table, then a line saying how many rows
/// were left out (or that the result was cut off). A statement without columns gives
/// `N rows changed`.
pub fn markdown(result: &QueryResult, max_rows: usize) -> String {
    if result.columns.is_empty() {
        return format!("{} rows changed", result.affected_rows);
    }
    let header: Vec<String> = result
        .columns
        .iter()
        .map(|c| c.replace('|', "\\|"))
        .collect();
    let mut out = format!(
        "| {} |\n|{}|\n",
        header.join(" | "),
        vec![" --- "; header.len()].join("|")
    );
    for row in result.rows.iter().take(max_rows) {
        let cells: Vec<String> = row.iter().map(cell_text).collect();
        out.push_str(&format!("| {} |\n", cells.join(" | ")));
    }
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
