//! The data view: one table, page by page, with a WHERE filter and one sort column. Ported from
//! draft PR #8 (`pane/dataview.rs`). This builds the SELECT; the pane runs it read-only on the
//! worker ([`crate::Worker::execute_read_only`]), so a filter can never write, and keeps the
//! state. It asks for one row more than a page, so it knows whether there is a next page.

use robotou_core::t;

/// Rows per page.
pub const PAGE_SIZE: usize = 200;

/// What the data view shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataView {
    pub table: String,
    /// The text after `WHERE`; empty for none. The user's own SQL expression.
    pub filter: String,
    /// Sort column and whether it ascends; `None` keeps the table order.
    pub sort: Option<(String, bool)>,
    /// First row of the page.
    pub offset: usize,
    /// The last page fetched had a row after it.
    pub more: bool,
    /// The name the table's implicit rowid is selected under, first, when the rowid is how
    /// edited rows are found again ([`crate::edits::Key::Rowid`]).
    pub rowid: Option<String>,
}

/// `name` as an SQL identifier.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl DataView {
    /// `table` from its first row, unfiltered and unsorted.
    pub fn new(table: &str) -> Self {
        Self {
            table: table.to_string(),
            filter: String::new(),
            sort: None,
            offset: 0,
            more: false,
            rowid: None,
        }
    }

    /// The SELECT for the current page, with one extra row to tell whether more follow.
    pub fn query(&self) -> String {
        let rowid = self
            .rowid
            .as_deref()
            .map(|name| format!("{}, ", quote_ident(name)))
            .unwrap_or_default();
        let mut sql = format!("SELECT {rowid}* FROM {}", quote_ident(&self.table));
        let filter = self.filter.trim();
        if !filter.is_empty() {
            // Parenthesised and on its own line, so a trailing `-- comment` cannot swallow
            // the rest and an OR cannot escape the clause.
            sql.push_str(&format!(" WHERE (\n{filter}\n)"));
        }
        if let Some((column, ascending)) = &self.sort {
            sql.push_str(&format!(
                " ORDER BY {} {}",
                quote_ident(column),
                if *ascending { "ASC" } else { "DESC" }
            ));
        }
        sql.push_str(&format!(" LIMIT {} OFFSET {}", PAGE_SIZE + 1, self.offset));
        sql
    }

    /// Rows to keep from a fetched page (the extra one is only a look-ahead), and records
    /// whether there is a next page.
    pub fn page_fetched(&mut self, rows: usize) -> usize {
        self.more = rows > PAGE_SIZE;
        rows.min(PAGE_SIZE)
    }

    /// A new filter (empty clears it): the first page again.
    pub fn set_filter(&mut self, filter: &str) {
        self.filter = filter.trim().to_string();
        self.offset = 0;
    }

    /// Sorts by `column` in that direction (`None` clears): the first page again.
    pub fn set_sort(&mut self, sort: Option<(String, bool)>) {
        self.sort = sort;
        self.offset = 0;
    }

    /// Sort by `column`: ascending, then descending, then not sorted.
    pub fn cycle_sort(&mut self, column: &str) {
        let next = match &self.sort {
            Some((c, true)) if c == column => Some((column.to_string(), false)),
            Some((c, false)) if c == column => None,
            _ => Some((column.to_string(), true)),
        };
        self.set_sort(next);
    }

    /// Moves to the next page. False when there is none.
    pub fn next_page(&mut self) -> bool {
        if self.more {
            self.offset += PAGE_SIZE;
        }
        self.more
    }

    /// Moves to the previous page. False on the first.
    pub fn prev_page(&mut self) -> bool {
        let moved = self.offset > 0;
        self.offset = self.offset.saturating_sub(PAGE_SIZE);
        moved
    }

    /// `users: rows 201–400 · filter: x > 1 · sort: name desc`, for `rows` rows shown.
    pub fn describe(&self, rows: usize) -> String {
        let mut out = if rows == 0 {
            t!("{table}: no rows", table = self.table)
        } else {
            t!(
                "{table}: rows {first}–{last}{more}",
                table = self.table,
                first = self.offset + 1,
                last = self.offset + rows,
                more = if self.more { "+" } else { "" }
            )
        };
        if !self.filter.is_empty() {
            let filter = self.filter.split_whitespace().collect::<Vec<_>>().join(" ");
            out.push_str(&format!(" · {}", t!("filter: {filter}", filter)));
        }
        if let Some((column, ascending)) = &self.sort {
            let sort = if *ascending {
                t!("sort: {column} asc", column)
            } else {
                t!("sort: {column} desc", column)
            };
            out.push_str(&format!(" · {sort}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_select_follows_filter_sort_and_page() {
        let mut view = DataView::new("my \"t\"");
        assert_eq!(
            view.query(),
            "SELECT * FROM \"my \"\"t\"\"\" LIMIT 201 OFFSET 0"
        );
        view.set_filter("  state = 'open' -- open only ");
        view.cycle_sort("title");
        assert_eq!(
            view.query(),
            "SELECT * FROM \"my \"\"t\"\"\" WHERE (\nstate = 'open' -- open only\n) ORDER BY \"title\" ASC LIMIT 201 OFFSET 0"
        );
        view.cycle_sort("title");
        assert_eq!(view.sort, Some(("title".into(), false)));
        view.rowid = Some("_rowid_".into());
        assert!(view.query().starts_with("SELECT \"_rowid_\", * FROM"));
        view.rowid = None;
        view.cycle_sort("title");
        assert_eq!(view.sort, None);
        view.cycle_sort("a");
        view.cycle_sort("b");
        assert_eq!(
            view.sort,
            Some(("b".into(), true)),
            "another column starts ascending"
        );
    }

    #[test]
    fn paging_uses_the_look_ahead_row() {
        let mut view = DataView::new("t");
        assert_eq!(view.page_fetched(PAGE_SIZE + 1), PAGE_SIZE);
        assert!(view.next_page());
        assert_eq!(view.offset, PAGE_SIZE);
        assert_eq!(view.describe(PAGE_SIZE), "t: rows 201–400+");
        assert_eq!(view.page_fetched(PAGE_SIZE), PAGE_SIZE);
        assert!(!view.next_page(), "exactly a full page: nothing after it");
        assert_eq!(view.offset, PAGE_SIZE);
        assert!(view.prev_page());
        assert!(!view.prev_page());
        assert_eq!(view.offset, 0);
        view.offset = 400;
        view.set_filter("x > 1");
        assert_eq!(view.offset, 0, "a new filter starts at the first page");
        view.set_sort(Some(("x".into(), false)));
        assert_eq!(
            view.describe(0),
            "t: no rows · filter: x > 1 · sort: x desc"
        );
    }
}
