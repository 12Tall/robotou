//! The data view: a console over one table, with a WHERE filter, one sort column and paging. Its
//! SELECT is generated from that state and shown in the editor. Editing the SQL by hand makes it
//! a custom query, and the filter bar is then disabled until the table view is restored.

use crate::edits::quote_ident;

/// Rows per page, in the order the page-size button cycles through them.
pub const PAGE_SIZES: [usize; 3] = [50, 200, 1000];
/// Rows per page when a table is opened.
pub const DEFAULT_SIZE: usize = 200;

/// What a data console shows and how the SELECT for it is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataView {
    /// The table.
    pub table: String,
    /// The filter in force (the text after `WHERE`); empty for none.
    pub filter: String,
    /// The filter being typed; applied with Enter.
    pub draft: String,
    /// Sort column and whether it ascends; `None` keeps the table order.
    pub sort: Option<(String, bool)>,
    /// Rows per page.
    pub size: usize,
    /// First row of the page.
    pub offset: usize,
    /// The SELECT generated from the state above.
    pub generated: String,
}

impl DataView {
    /// A view of `table` at its first page, unfiltered and unsorted.
    pub fn new(table: &str) -> DataView {
        let mut view = DataView {
            table: table.to_string(),
            filter: String::new(),
            draft: String::new(),
            sort: None,
            size: DEFAULT_SIZE,
            offset: 0,
            generated: String::new(),
        };
        view.refresh();
        view
    }

    /// The SELECT for the current state.
    pub fn generate(&self) -> String {
        let mut sql = format!("SELECT * FROM {}", quote_ident(&self.table));
        let filter = self.filter.trim();
        if !filter.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(filter);
        }
        if let Some((column, ascending)) = &self.sort {
            sql.push_str(&format!(
                " ORDER BY {} {}",
                quote_ident(column),
                if *ascending { "ASC" } else { "DESC" }
            ));
        }
        sql.push_str(&format!(" LIMIT {} OFFSET {}", self.size, self.offset));
        sql
    }

    /// Regenerates [`DataView::generated`] from the state.
    pub fn refresh(&mut self) {
        self.generated = self.generate();
    }

    /// Whether `editor_text` is no longer the SELECT this view generates.
    pub fn is_custom(&self, editor_text: &str) -> bool {
        editor_text.trim() != self.generated.trim()
    }

    /// Applies the typed filter: the first page again.
    pub fn apply_filter(&mut self) {
        self.filter = self.draft.trim().to_string();
        self.offset = 0;
        self.refresh();
    }

    /// Discards the typed filter and goes back to the applied one.
    pub fn revert_draft(&mut self) {
        self.draft = self.filter.clone();
    }

    /// Moves to the next page; `more` says the current page was full.
    pub fn next_page(&mut self, more: bool) {
        if more {
            self.offset += self.size;
            self.refresh();
        }
    }

    /// Moves to the previous page.
    pub fn prev_page(&mut self) {
        if self.offset > 0 {
            self.offset = self.offset.saturating_sub(self.size);
            self.refresh();
        }
    }

    /// Next page size; the offset stays on a page boundary.
    pub fn cycle_size(&mut self) {
        let index = PAGE_SIZES
            .iter()
            .position(|&s| s == self.size)
            .map_or(0, |i| (i + 1) % PAGE_SIZES.len());
        self.size = PAGE_SIZES[index];
        self.offset = self.offset / self.size * self.size;
        self.refresh();
    }

    /// Sort by `column`: ascending, then descending, then not sorted, then ascending again for
    /// another column.
    pub fn cycle_sort(&mut self, column: &str) {
        self.sort = match &self.sort {
            Some((c, true)) if c == column => Some((column.to_string(), false)),
            Some((c, false)) if c == column => None,
            _ => Some((column.to_string(), true)),
        };
        self.refresh();
    }
}

/// Whether `sql` reads `table`: its name follows a FROM or JOIN (a simple word match, so
/// `main.users` and quoted names count).
pub fn references_table(sql: &str, table: &str) -> bool {
    let words: Vec<&str> = sql
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | ')' | ';'))
        .filter(|w| !w.is_empty())
        .collect();
    words.windows(2).any(|pair| {
        let keyword = pair[0].eq_ignore_ascii_case("from") || pair[0].eq_ignore_ascii_case("join");
        keyword && plain_name(pair[1]).eq_ignore_ascii_case(table)
    })
}

/// The table part of a possibly quoted or schema-qualified name.
fn plain_name(word: &str) -> &str {
    let last = word.rsplit('.').next().unwrap_or(word);
    last.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_view_generates_the_plain_select() {
        let view = DataView::new("users");
        assert_eq!(view.generated, "SELECT * FROM \"users\" LIMIT 200 OFFSET 0");
    }

    #[test]
    fn filter_sort_and_paging_regenerate_the_select() {
        let mut view = DataView::new("issues");
        view.draft = "  state = 'open'  ".into();
        view.apply_filter();
        assert_eq!(
            view.generated,
            "SELECT * FROM \"issues\" WHERE state = 'open' LIMIT 200 OFFSET 0"
        );
        view.cycle_sort("title");
        assert_eq!(view.sort, Some(("title".into(), true)));
        view.cycle_sort("title");
        assert_eq!(view.sort, Some(("title".into(), false)));
        assert!(view
            .generated
            .ends_with("ORDER BY \"title\" DESC LIMIT 200 OFFSET 0"));
        view.cycle_sort("title");
        assert_eq!(view.sort, None);
        view.next_page(true);
        assert_eq!(view.offset, 200);
        assert!(view.generated.ends_with("LIMIT 200 OFFSET 200"));
        view.next_page(false);
        assert_eq!(view.offset, 200, "a short page has no next page");
        view.prev_page();
        view.prev_page();
        assert_eq!(view.offset, 0);
        view.cycle_size();
        assert_eq!(view.size, 1000);
        view.offset = 2500;
        view.cycle_size();
        assert_eq!(view.size, 50);
        assert_eq!(view.offset, 2500);
    }

    #[test]
    fn applying_a_filter_goes_back_to_the_first_page() {
        let mut view = DataView::new("t");
        view.offset = 400;
        view.draft = "x > 1".into();
        view.apply_filter();
        assert_eq!(view.offset, 0);
        view.draft = "typed".into();
        view.revert_draft();
        assert_eq!(view.draft, "x > 1");
    }

    #[test]
    fn a_hand_edited_select_is_custom() {
        let view = DataView::new("users");
        assert!(!view.is_custom("SELECT * FROM \"users\" LIMIT 200 OFFSET 0\n"));
        assert!(view.is_custom("SELECT id FROM users"));
    }

    #[test]
    fn references_match_from_and_join_tables() {
        assert!(references_table("SELECT * FROM users WHERE 1", "users"));
        assert!(references_table(
            "select i.id from issues i join USERS u on u.name = i.assignee",
            "users"
        ));
        assert!(references_table("SELECT * FROM \"users\"", "users"));
        assert!(references_table("SELECT * FROM main.users", "users"));
        assert!(!references_table("SELECT * FROM userss", "users"));
        assert!(!references_table("SELECT name FROM issues", "users"));
        assert!(!references_table("UPDATE users SET name = 'x'", "users"));
    }
}
