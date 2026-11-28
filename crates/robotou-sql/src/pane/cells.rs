//! Editing the cells of an editable grid: the cell being typed in, the parse of the typed text by
//! the column's affinity, the pending updates, deletes and new rows, and the statements they
//! become. Loaded rows are never changed in place; the grid shows pending values over them.

use std::collections::BTreeMap;

use super::grid::Grid;
use crate::db::Dialect;
use crate::edits::RowKey;
use crate::value::Value;

/// What the user types for NULL (in addition to Ctrl+Shift+N).
pub const NULL_TEXT: &str = "\\N";
/// Shown in a blank cell of a new row: the column takes its DEFAULT.
pub const BLANK_MARK: &str = "·";
/// Message when a key needs an editable result.
pub const READ_ONLY: &str = "read-only result (needs a single table with its primary key)";

/// The cell being typed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellEdit {
    /// Row of the grid (may be a new row).
    pub row: usize,
    /// Column of the grid.
    pub col: usize,
    /// The text as typed so far.
    pub text: String,
    /// Cursor in characters.
    pub cursor: usize,
    /// The text the cell showed when editing began. Committing it unchanged changes nothing.
    pub start: String,
}

/// How a cell is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellState {
    /// Unchanged.
    Plain,
    /// Changed by a pending update.
    Changed,
    /// Its row is marked for deletion.
    Deleted,
    /// In a new row.
    Added,
}

/// The affinity SQLite gives a declared type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Affinity {
    Integer,
    Real,
    Numeric,
    Blob,
    Text,
}

/// The affinity of a declared column type, by SQLite's rules. No declared type means text.
pub fn affinity(decl: Option<&str>) -> Affinity {
    let Some(decl) = decl.map(str::to_ascii_uppercase) else {
        return Affinity::Text;
    };
    if decl.trim().is_empty() {
        Affinity::Text
    } else if decl.contains("INT") {
        Affinity::Integer
    } else if decl.contains("CHAR") || decl.contains("CLOB") || decl.contains("TEXT") {
        Affinity::Text
    } else if decl.contains("BLOB") {
        Affinity::Blob
    } else if decl.contains("REAL") || decl.contains("FLOA") || decl.contains("DOUB") {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

/// Parses typed text into a value for a column declared as `decl`. `\N` is NULL. Errors name the
/// problem and are shown to the user; the cell stays in edit.
pub fn parse_value(text: &str, decl: Option<&str>) -> Result<Value, String> {
    if text == NULL_TEXT {
        return Ok(Value::Null);
    }
    let trimmed = text.trim();
    match affinity(decl) {
        Affinity::Text => Ok(Value::Text(text.to_string())),
        Affinity::Integer => trimmed
            .parse::<i64>()
            .map(Value::Integer)
            .map_err(|_| format!("not an integer: {text}  (\\N for NULL)")),
        Affinity::Real => match trimmed.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(Value::Real(f)),
            _ => Err(format!("not a number: {text}  (\\N for NULL)")),
        },
        Affinity::Numeric => {
            if let Ok(i) = trimmed.parse::<i64>() {
                Ok(Value::Integer(i))
            } else {
                match trimmed.parse::<f64>() {
                    Ok(f) if f.is_finite() => Ok(Value::Real(f)),
                    _ => Ok(Value::Text(text.to_string())),
                }
            }
        }
        Affinity::Blob => parse_hex(trimmed)
            .map(Value::Blob)
            .ok_or_else(|| format!("not hex bytes: {text}  (x'0a1b' or 0a1b)")),
    }
}

/// Bytes of `x'0a1b'`, `X'0A1B'`, `0x0a1b` or `0a1b`. `None` for anything else.
pub fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let inner = if (text.starts_with("x'") || text.starts_with("X'")) && text.ends_with('\'') {
        &text[2..text.len() - 1]
    } else if let Some(rest) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        rest
    } else {
        text
    };
    if inner.len() % 2 != 0 || !inner.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..inner.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&inner[i..i + 2], 16).ok())
        .collect()
}

/// Whether two values are the same stored value (NaN equals NaN, unlike `==`).
pub fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Integer(x), Value::Integer(y)) => x == y,
        (Value::Real(x), Value::Real(y)) => x.to_bits() == y.to_bits(),
        (Value::Text(x), Value::Text(y)) => x == y,
        (Value::Blob(x), Value::Blob(y)) => x == y,
        _ => false,
    }
}

/// The text an editor starts with for `value`: empty for NULL, `x'..'` for blobs.
pub fn edit_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Blob(_) => value.to_sql_literal(Dialect::Sqlite),
        other => other.display(),
    }
}

impl Grid {
    /// Whether the rows of this grid can be edited.
    pub fn editable(&self) -> bool {
        self.target.is_some()
    }

    /// Rows of the grid, loaded and new.
    pub fn row_count(&self) -> usize {
        self.rows.len() + self.added.len()
    }

    /// Whether anything is waiting to be saved.
    pub fn has_pending(&self) -> bool {
        !self.edits.is_empty() || !self.added.is_empty()
    }

    /// The key of loaded row `row`, from the row as it was loaded (never from edited values).
    pub fn key_of(&self, row: usize) -> Option<RowKey> {
        let target = self.target.as_ref()?;
        target.row_key(self.rows.get(row)?)
    }

    /// Name of the table column behind grid column `col`.
    pub fn column_name(&self, col: usize) -> Option<String> {
        self.columns.get(col)?.origin_column.clone()
    }

    /// The value a loaded cell shows: its pending update, or the loaded value.
    pub fn pending_value(&self, row: usize, col: usize) -> Option<Value> {
        if let (Some(key), Some(name)) = (self.key_of(row), self.column_name(col)) {
            if let Some(value) = self.edits.updates.get(&key).and_then(|m| m.get(&name)) {
                return Some(value.clone());
            }
        }
        self.rows.get(row)?.get(col).cloned()
    }

    /// How the cell at (`row`, `col`) is drawn.
    pub fn cell_state(&self, row: usize, col: usize) -> CellState {
        if row >= self.rows.len() {
            return CellState::Added;
        }
        let Some(key) = self.key_of(row) else {
            return CellState::Plain;
        };
        if self.edits.deletes.contains(&key) {
            return CellState::Deleted;
        }
        match self.column_name(col) {
            Some(name)
                if self
                    .edits
                    .updates
                    .get(&key)
                    .is_some_and(|m| m.contains_key(&name)) =>
            {
                CellState::Changed
            }
            _ => CellState::Plain,
        }
    }

    /// The text a cell shows, pending changes included. Blank cells of new rows show a dot.
    pub fn shown_text(&self, row: usize, col: usize) -> String {
        if row >= self.rows.len() {
            return match self
                .added
                .get(row - self.rows.len())
                .and_then(|r| r.get(col))
            {
                Some(Some(value)) => value.display(),
                _ => BLANK_MARK.to_string(),
            };
        }
        self.pending_value(row, col)
            .map(|v| v.display())
            .unwrap_or_default()
    }

    /// Starts editing the cell under the cursor. A typed character replaces the text; without
    /// one the existing text is edited.
    pub fn start_edit(&mut self, typed: Option<char>) -> Result<(), String> {
        if !self.editable() {
            return Err(READ_ONLY.to_string());
        }
        let (row, col) = (self.row, self.col);
        if row >= self.row_count() {
            return Err("no row under the cursor".to_string());
        }
        if self
            .key_of(row)
            .is_some_and(|k| self.edits.deletes.contains(&k))
        {
            return Err("row is marked for deletion; Del undoes that".to_string());
        }
        let start = if row >= self.rows.len() {
            match self.added[row - self.rows.len()].get(col) {
                Some(Some(value)) => edit_text(value),
                _ => String::new(),
            }
        } else {
            self.pending_value(row, col)
                .map(|v| edit_text(&v))
                .unwrap_or_default()
        };
        let (text, cursor) = match typed {
            Some(c) => (c.to_string(), 1),
            None => (start.clone(), start.chars().count()),
        };
        self.cell_edit = Some(CellEdit {
            row,
            col,
            text,
            cursor,
            start,
        });
        Ok(())
    }

    /// Inserts a character at the edit cursor.
    pub fn edit_insert(&mut self, c: char) {
        if let Some(edit) = self.cell_edit.as_mut() {
            let mut chars: Vec<char> = edit.text.chars().collect();
            chars.insert(edit.cursor, c);
            edit.text = chars.into_iter().collect();
            edit.cursor += 1;
        }
    }

    /// Deletes the character before the edit cursor (`forward` false) or after it.
    pub fn edit_delete(&mut self, forward: bool) {
        if let Some(edit) = self.cell_edit.as_mut() {
            let mut chars: Vec<char> = edit.text.chars().collect();
            if forward {
                if edit.cursor < chars.len() {
                    chars.remove(edit.cursor);
                }
            } else if edit.cursor > 0 {
                edit.cursor -= 1;
                chars.remove(edit.cursor);
            }
            edit.text = chars.into_iter().collect();
        }
    }

    /// Moves the edit cursor to `pos` (clamped to the text), or to its end when `None`.
    pub fn edit_move(&mut self, pos: Option<isize>) {
        if let Some(edit) = self.cell_edit.as_mut() {
            let len = edit.text.chars().count();
            edit.cursor = match pos {
                Some(p) => p.clamp(0, len as isize) as usize,
                None => len,
            };
        }
    }

    /// Applies the cell being typed in. On an error the edit stays open and nothing changes.
    pub fn commit_edit(&mut self) -> Result<(), String> {
        let Some(edit) = self.cell_edit.clone() else {
            return Ok(());
        };
        if edit.text == edit.start {
            self.cell_edit = None;
            return Ok(());
        }
        let decl = self.columns.get(edit.col).and_then(|c| c.decl_type.clone());
        if edit.row >= self.rows.len() {
            let value = if edit.text.is_empty() {
                None
            } else {
                Some(parse_value(&edit.text, decl.as_deref())?)
            };
            let index = edit.row - self.rows.len();
            self.added[index][edit.col] = value;
        } else {
            let value = parse_value(&edit.text, decl.as_deref())?;
            let key = self
                .key_of(edit.row)
                .ok_or_else(|| "this row has no primary key value".to_string())?;
            let name = self
                .column_name(edit.col)
                .ok_or_else(|| "this column is not a table column".to_string())?;
            let original = self.rows[edit.row][edit.col].clone();
            let empty = {
                let changes = self.edits.updates.entry(key.clone()).or_default();
                if same_value(&value, &original) {
                    changes.remove(&name);
                } else {
                    changes.insert(name, value);
                }
                changes.is_empty()
            };
            if empty {
                self.edits.updates.remove(&key);
            }
        }
        self.cell_edit = None;
        Ok(())
    }

    /// Ends the cell edit without applying it.
    pub fn cancel_edit(&mut self) {
        self.cell_edit = None;
    }

    /// Sets the cell being edited (or the cell under the cursor) to NULL and applies it.
    pub fn null_and_commit(&mut self) -> Result<(), String> {
        if self.cell_edit.is_none() {
            self.start_edit(None)?;
        }
        if let Some(edit) = self.cell_edit.as_mut() {
            edit.text = NULL_TEXT.to_string();
            edit.cursor = NULL_TEXT.chars().count();
        }
        self.commit_edit()
    }

    /// Marks the row under the cursor for deletion, or unmarks it. A new row is removed.
    pub fn toggle_delete(&mut self) -> Result<&'static str, String> {
        if self.row_count() == 0 {
            return Err("no row under the cursor".to_string());
        }
        self.cell_edit = None;
        if self.row >= self.rows.len() {
            self.added.remove(self.row - self.rows.len());
            self.row = self.row.min(self.row_count().saturating_sub(1));
            return Ok("new row removed");
        }
        let key = self
            .key_of(self.row)
            .ok_or_else(|| "this row has no primary key value".to_string())?;
        if self.edits.deletes.remove(&key) {
            Ok("deletion undone")
        } else {
            self.edits.deletes.insert(key);
            Ok("row marked for deletion · Ctrl+S saves")
        }
    }

    /// Adds a new row after the last one. Its cells are blank, so the DEFAULTs apply.
    pub fn add_row(&mut self) {
        self.cell_edit = None;
        self.added.push(vec![None; self.columns.len()]);
        self.row = self.row_count() - 1;
    }

    /// The statements that save the pending changes, in order, for table `table`.
    pub fn statements(&self, table: &str) -> Vec<String> {
        let mut edits = self.edits.clone();
        for row in &self.added {
            let values: BTreeMap<String, Value> = row
                .iter()
                .enumerate()
                .filter_map(|(col, value)| {
                    let value = value.clone()?;
                    Some((self.column_name(col)?, value))
                })
                .collect();
            edits.inserts.push(values);
        }
        edits.to_sql(table, Dialect::Sqlite)
    }

    /// Forgets every pending change (after a successful save).
    pub fn clear_pending(&mut self) {
        self.edits = Default::default();
        self.added.clear();
        self.cell_edit = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affinity_follows_sqlite_rules() {
        assert_eq!(affinity(Some("INTEGER")), Affinity::Integer);
        assert_eq!(affinity(Some("bigint")), Affinity::Integer);
        assert_eq!(affinity(Some("VARCHAR(20)")), Affinity::Text);
        assert_eq!(affinity(Some("DATE")), Affinity::Numeric);
        assert_eq!(affinity(Some("DOUBLE")), Affinity::Real);
        assert_eq!(affinity(Some("BLOB")), Affinity::Blob);
        assert_eq!(affinity(Some("")), Affinity::Text);
        assert_eq!(affinity(None), Affinity::Text);
    }

    #[test]
    fn typed_text_is_parsed_by_affinity() {
        assert_eq!(parse_value("42", Some("INTEGER")), Ok(Value::Integer(42)));
        assert!(parse_value("4x", Some("INTEGER"))
            .unwrap_err()
            .contains("not an integer"));
        assert_eq!(parse_value("1.5", Some("REAL")), Ok(Value::Real(1.5)));
        assert!(parse_value("nan", Some("REAL")).is_err());
        assert_eq!(
            parse_value("0a1B", Some("BLOB")),
            Ok(Value::Blob(vec![0x0a, 0x1b]))
        );
        assert_eq!(
            parse_value("x'ff'", Some("BLOB")),
            Ok(Value::Blob(vec![0xff]))
        );
        assert!(parse_value("zz", Some("BLOB")).is_err());
        assert_eq!(parse_value("7", Some("TEXT")), Ok(Value::Text("7".into())));
        assert_eq!(parse_value("7", Some("")), Ok(Value::Text("7".into())));
        assert_eq!(parse_value("7", Some("NUMERIC")), Ok(Value::Integer(7)));
        assert_eq!(
            parse_value("x", Some("NUMERIC")),
            Ok(Value::Text("x".into()))
        );
        assert_eq!(parse_value("\\N", Some("TEXT")), Ok(Value::Null));
        assert_eq!(
            parse_value("NULL", Some("TEXT")),
            Ok(Value::Text("NULL".into()))
        );
    }

    #[test]
    fn same_value_compares_stored_values() {
        assert!(same_value(&Value::Null, &Value::Null));
        assert!(!same_value(&Value::Integer(1), &Value::Text("1".into())));
        assert!(same_value(&Value::Real(f64::NAN), &Value::Real(f64::NAN)));
    }

    #[test]
    fn edit_text_shows_null_as_empty_and_blobs_as_literals() {
        assert_eq!(edit_text(&Value::Null), "");
        assert_eq!(edit_text(&Value::Blob(vec![1, 255])), "X'01ff'");
        assert_eq!(edit_text(&Value::Integer(5)), "5");
    }
}
