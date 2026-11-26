//! The connections tree on the left of the pane: connections, their tables and views, and the
//! columns and indexes of each table. The rows are rebuilt from the connections on every
//! draw, so the cursor is an index into this list.

use std::collections::BTreeSet;

use ratatui::style::Color;

use super::conn::{Conn, State};

/// One row of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    /// A connection, by index.
    Conn(usize),
    /// A table or view: connection, table index in the schema.
    Table(usize, usize),
    /// A column: connection, table index, column index.
    Column(usize, usize, usize),
    /// An index: connection, table index, index index.
    Index(usize, usize, usize),
    /// A line of text under a connection: connecting, an error, reading the schema.
    Note(usize, String),
    /// The `+ connection` row.
    Add,
}

/// The rows the tree shows, in order.
pub fn nodes(
    conns: &[Conn],
    expanded: &BTreeSet<String>,
    open_tables: &BTreeSet<(String, String)>,
) -> Vec<Node> {
    let mut out = Vec::new();
    for (ci, conn) in conns.iter().enumerate() {
        out.push(Node::Conn(ci));
        if !expanded.contains(&conn.entry.name) {
            continue;
        }
        match (&conn.state, &conn.schema) {
            (State::Failed(message), _) => out.push(Node::Note(ci, format!("error: {message}"))),
            (State::Ready { .. }, Some(schema)) => {
                for (ti, table) in schema.tables.iter().enumerate() {
                    out.push(Node::Table(ci, ti));
                    if !open_tables.contains(&(conn.entry.name.clone(), table.name.clone())) {
                        continue;
                    }
                    out.extend((0..table.columns.len()).map(|k| Node::Column(ci, ti, k)));
                    out.extend((0..table.indexes.len()).map(|k| Node::Index(ci, ti, k)));
                }
            }
            (State::Idle | State::Opening, _) => {
                out.push(Node::Note(ci, "connecting…".to_string()))
            }
            _ => out.push(Node::Note(ci, "reading schema…".to_string())),
        }
    }
    out.push(Node::Add);
    out
}

/// The colour of a connection entry (`red`, `green`, `#rrggbb` …), `None` when unset or unknown.
pub fn color_of(name: Option<&str>) -> Option<Color> {
    let name = name?.trim().to_ascii_lowercase();
    if let Some(hex) = name.strip_prefix('#') {
        if hex.len() == 6 {
            let value = u32::from_str_radix(hex, 16).ok()?;
            return Some(Color::Rgb(
                (value >> 16) as u8,
                (value >> 8) as u8,
                value as u8,
            ));
        }
        return None;
    }
    Some(match name.as_str() {
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" | "purple" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::White,
        "orange" => Color::Rgb(255, 150, 0),
        _ => return None,
    })
}

/// The text of a column row: name, type, key and foreign-key markers.
pub fn column_text(conn: &Conn, table: usize, column: usize) -> Option<String> {
    let schema = conn.schema.as_ref()?;
    let table = schema.tables.get(table)?;
    let col = table.columns.get(column)?;
    let mut text = format!("{} {}", col.name, col.decl_type);
    if col.pk_position > 0 {
        text.push_str(" 🔑");
    }
    if table
        .indexes
        .iter()
        .any(|idx| idx.columns.contains(&col.name))
    {
        text.push_str(" ⚡");
    }
    if let Some(fk) = table
        .foreign_keys
        .iter()
        .find(|fk| fk.columns.contains(&col.name))
    {
        let target = fk
            .columns
            .iter()
            .position(|c| c == &col.name)
            .and_then(|i| fk.ref_columns.get(i))
            .cloned()
            .unwrap_or_default();
        text.push_str(&format!(" 🔗 {}.{}", fk.ref_table, target));
    }
    Some(text)
}

/// The text of an index row: `⚡ name (a, b)`, unique indexes marked.
pub fn index_text(conn: &Conn, table: usize, index: usize) -> Option<String> {
    let schema = conn.schema.as_ref()?;
    let idx = schema.tables.get(table)?.indexes.get(index)?;
    let unique = if idx.unique { " unique" } else { "" };
    Some(format!(
        "⚡ {} ({}){unique}",
        idx.name,
        idx.columns.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_names_and_hex_codes() {
        assert_eq!(color_of(Some("Red")), Some(Color::Red));
        assert_eq!(color_of(Some("#102030")), Some(Color::Rgb(16, 32, 48)));
        assert_eq!(color_of(Some("#nope")), None);
        assert_eq!(color_of(None), None);
    }
}
