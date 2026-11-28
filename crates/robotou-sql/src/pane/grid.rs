//! The result grid: one result set with the rows loaded so far, the cell cursor and the scroll.
//! Pages arrive from the worker; the grid only knows how to lay its cells out and move through
//! them.

use unicode_width::UnicodeWidthStr;

use super::cells::CellEdit;
use crate::db::{ColumnMeta, Page};
use crate::edits::{EditTarget, PendingEdits};
use crate::value::Value;
use crate::worker::QueryHandle;

/// Narrowest column in cells.
pub const MIN_WIDTH: usize = 4;
/// Widest column in cells; longer values are cut with `…`.
pub const MAX_WIDTH: usize = 40;
/// Cells between two columns.
pub const SEP: usize = 3;
/// Rows looked at when sizing the columns; later rows keep the sizes.
const SIZE_SAMPLE: usize = 500;
/// Rows from the end at which scrolling asks for the next page.
const PREFETCH: usize = 20;

/// Where one visible column is drawn: its index, its first cell relative to the grid, its width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColSpan {
    pub index: usize,
    pub x: usize,
    pub width: usize,
}

/// One result set and its cursor.
#[derive(Debug)]
pub struct Grid {
    /// Result columns.
    pub columns: Vec<ColumnMeta>,
    /// The rows loaded so far.
    pub rows: Vec<Vec<Value>>,
    /// Width of each column in cells.
    pub widths: Vec<usize>,
    /// Every row is loaded.
    pub done: bool,
    /// The worker's open query, while more rows may follow.
    pub handle: Option<QueryHandle>,
    /// A page was asked for and has not arrived.
    pub fetching: bool,
    /// The query was closed before its last row (another statement ran on the connection).
    pub truncated: bool,
    /// Selected row.
    pub row: usize,
    /// Selected column.
    pub col: usize,
    /// First visible row.
    pub top: usize,
    /// First visible column.
    pub left: usize,
    /// Rows that fit at the last render.
    pub view_rows: usize,
    /// The statement that produced the grid. A save runs it again.
    pub sql: String,
    /// Where the rows come from, when the result is editable.
    pub target: Option<EditTarget>,
    /// Pending updates and deletes of loaded rows.
    pub edits: PendingEdits,
    /// New rows, after the loaded ones. `None` cells are blank and take the column's DEFAULT.
    pub added: Vec<Vec<Option<Value>>>,
    /// The cell being typed in.
    pub cell_edit: Option<CellEdit>,
    /// The cursor is on the header row (data views sort from there).
    pub on_header: bool,
}

impl Grid {
    /// A grid from its first page. `handle` is the open query, kept only while rows remain.
    pub fn new(page: Page, handle: Option<QueryHandle>) -> Grid {
        let mut grid = Grid {
            columns: page.columns,
            rows: page.rows,
            widths: Vec::new(),
            done: page.done,
            handle: if page.done { None } else { handle },
            fetching: false,
            truncated: false,
            row: 0,
            col: 0,
            top: 0,
            left: 0,
            view_rows: 0,
            sql: String::new(),
            target: None,
            edits: PendingEdits::default(),
            added: Vec::new(),
            cell_edit: None,
            on_header: false,
        };
        grid.widths = column_widths(&grid.columns, &grid.rows);
        grid
    }

    /// Appends a page of rows.
    pub fn push_page(&mut self, page: Page) {
        self.fetching = false;
        self.rows.extend(page.rows);
        self.done = page.done;
        if page.done {
            self.handle = None;
        }
        self.widths = column_widths(&self.columns, &self.rows);
    }

    /// The text of a cell as the grid shows it.
    pub fn cell_text(&self, row: usize, col: usize) -> String {
        self.rows
            .get(row)
            .and_then(|r| r.get(col))
            .map(Value::display)
            .unwrap_or_default()
    }

    /// The value of a cell.
    pub fn cell(&self, row: usize, col: usize) -> Option<&Value> {
        self.rows.get(row).and_then(|r| r.get(col))
    }

    /// Pending value of a loaded row, or the value of a new one; blank cells give `None`.
    pub fn cell_value(&self, row: usize, col: usize) -> Option<Value> {
        if row < self.rows.len() {
            self.pending_value(row, col)
        } else {
            self.added.get(row - self.rows.len())?.get(col)?.clone()
        }
    }

    /// Moves the cursor by `dr` rows and `dc` columns, staying inside the loaded rows.
    pub fn step(&mut self, dr: isize, dc: isize) {
        let last_row = self.row_count().saturating_sub(1);
        let last_col = self.columns.len().saturating_sub(1);
        self.row = offset(self.row, dr).min(last_row);
        self.col = offset(self.col, dc).min(last_col);
    }

    /// Moves the cursor to a cell, clamped.
    pub fn move_to(&mut self, row: usize, col: usize) {
        self.row = row.min(self.row_count().saturating_sub(1));
        self.col = col.min(self.columns.len().saturating_sub(1));
    }

    /// True when the cursor is near the last loaded row and more rows can be asked for.
    pub fn want_more(&self) -> bool {
        self.handle.is_some()
            && !self.done
            && !self.fetching
            && self.row + PREFETCH >= self.rows.len()
    }

    /// The columns that fit in `width` cells when the first visible column is `left`.
    pub fn col_spans(&self, left: usize, width: usize) -> Vec<ColSpan> {
        let mut out = Vec::new();
        let mut x = 0;
        for index in left..self.columns.len() {
            let w = self.widths.get(index).copied().unwrap_or(MIN_WIDTH);
            if x + w > width && !out.is_empty() {
                break;
            }
            out.push(ColSpan {
                index,
                x,
                width: w.min(width.saturating_sub(x)).max(1),
            });
            x += w + SEP;
            if x >= width {
                break;
            }
        }
        out
    }

    /// Scrolls so that the cursor cell and the rows around it are on screen.
    pub fn follow(&mut self, width: usize) {
        // Before the first draw the height is unknown (0): keep the rows where they are.
        if self.view_rows > 0 {
            if self.row < self.top {
                self.top = self.row;
            }
            if self.row >= self.top + self.view_rows {
                self.top = self.row + 1 - self.view_rows;
            }
        }
        if self.col < self.left {
            self.left = self.col;
        }
        while self.left < self.col
            && !self
                .col_spans(self.left, width)
                .iter()
                .any(|s| s.index == self.col)
        {
            self.left += 1;
        }
    }
}

fn offset(value: usize, by: isize) -> usize {
    if by.is_negative() {
        value.saturating_sub(by.unsigned_abs())
    } else {
        value.saturating_add(by.unsigned_abs())
    }
}

/// Width of each column: the widest of its name, its declared type and the sampled values,
/// between [`MIN_WIDTH`] and [`MAX_WIDTH`].
pub fn column_widths(columns: &[ColumnMeta], rows: &[Vec<Value>]) -> Vec<usize> {
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let mut width = UnicodeWidthStr::width(column.name.as_str()).max(
                column
                    .decl_type
                    .as_deref()
                    .map_or(0, UnicodeWidthStr::width),
            );
            for row in rows.iter().take(SIZE_SAMPLE) {
                if let Some(value) = row.get(index) {
                    width = width.max(UnicodeWidthStr::width(value.display().as_str()));
                }
            }
            width.clamp(MIN_WIDTH, MAX_WIDTH)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            decl_type: Some("TEXT".into()),
            table: None,
            origin_column: None,
        }
    }

    fn page(rows: usize, done: bool) -> Page {
        Page {
            columns: vec![meta("id"), meta("name")],
            rows: (0..rows)
                .map(|i| vec![Value::Integer(i as i64), Value::Text(format!("n{i}"))])
                .collect(),
            done,
        }
    }

    #[test]
    fn widths_follow_content_within_limits() {
        let mut p = page(1, true);
        p.rows[0][1] = Value::Text("x".repeat(100));
        let grid = Grid::new(p, None);
        assert_eq!(grid.widths, vec![4, MAX_WIDTH]);
    }

    #[test]
    fn stepping_stays_inside_the_loaded_rows() {
        let mut grid = Grid::new(page(3, true), None);
        grid.step(10, 10);
        assert_eq!((grid.row, grid.col), (2, 1));
        grid.step(-10, -10);
        assert_eq!((grid.row, grid.col), (0, 0));
    }

    #[test]
    fn want_more_only_while_a_query_is_open_and_near_the_end() {
        let handle = Some(QueryHandle(7));
        let mut grid = Grid::new(page(200, false), handle);
        assert!(!grid.want_more(), "the first row is far from the end");
        grid.row = 199;
        assert!(grid.want_more());
        grid.fetching = true;
        assert!(!grid.want_more());
        grid.push_page(page(0, true));
        assert!(grid.done && grid.handle.is_none());
        assert!(!grid.want_more());
    }

    #[test]
    fn follow_scrolls_columns_into_view() {
        let columns: Vec<ColumnMeta> = (0..8).map(|i| meta(&format!("column_{i}"))).collect();
        let rows = vec![vec![Value::Text("abcdefghij".into()); 8]];
        let mut grid = Grid {
            widths: column_widths(&columns, &rows),
            columns,
            rows,
            done: true,
            handle: None,
            fetching: false,
            truncated: false,
            row: 0,
            col: 7,
            top: 0,
            left: 0,
            view_rows: 5,
            sql: String::new(),
            target: None,
            edits: PendingEdits::default(),
            added: Vec::new(),
            cell_edit: None,
            on_header: false,
        };
        grid.follow(30);
        let spans = grid.col_spans(grid.left, 30);
        assert!(spans.iter().any(|s| s.index == 7));
        assert!(grid.left > 0);
    }
}
