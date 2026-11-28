//! Autocomplete in the query editor. The pure part decides what is being completed at the cursor
//! (tables, columns of the statement's tables, columns of one alias, or keywords and functions),
//! lists the candidates and ranks them against the word typed so far. The pane part opens,
//! refilters and accepts the popup.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use super::SqlPane;
use crate::schema::Schema;

/// Keywords offered in a keyword context.
pub const KEYWORDS: &[&str] = &[
    "SELECT",
    "DISTINCT",
    "FROM",
    "WHERE",
    "GROUP",
    "BY",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "JOIN",
    "LEFT",
    "INNER",
    "OUTER",
    "CROSS",
    "ON",
    "USING",
    "AS",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "LIKE",
    "GLOB",
    "BETWEEN",
    "EXISTS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "REPLACE",
    "CREATE",
    "TABLE",
    "VIEW",
    "INDEX",
    "DROP",
    "ALTER",
    "UNION",
    "ALL",
    "WITH",
    "RECURSIVE",
    "ASC",
    "DESC",
    "PRAGMA",
    "EXPLAIN",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "IF",
    "PRIMARY",
    "KEY",
    "DEFAULT",
    "CHECK",
    "UNIQUE",
];

/// SQLite functions offered after the keywords.
pub const FUNCTIONS: &[&str] = &[
    "abs",
    "avg",
    "count",
    "coalesce",
    "date",
    "datetime",
    "group_concat",
    "ifnull",
    "instr",
    "json_extract",
    "julianday",
    "length",
    "lower",
    "max",
    "min",
    "nullif",
    "printf",
    "replace",
    "round",
    "strftime",
    "substr",
    "sum",
    "total",
    "trim",
    "typeof",
    "upper",
    "hex",
    "random",
    "time",
    "unicode",
    "last_insert_rowid",
    "changes",
    "zeroblob",
];

/// Keywords after which a table name is expected.
const TABLE_KEYWORDS: &[&str] = &["FROM", "JOIN", "INTO", "UPDATE", "TABLE"];
/// Keywords after which a column of the statement is expected.
const COLUMN_KEYWORDS: &[&str] = &[
    "SELECT", "WHERE", "SET", "ON", "AND", "OR", "BY", "HAVING", "DISTINCT", "WHEN", "THEN",
];
/// Words that end a table reference in a FROM clause.
const CLAUSE_WORDS: &[&str] = &[
    "WHERE", "GROUP", "ORDER", "LIMIT", "ON", "USING", "JOIN", "LEFT", "RIGHT", "INNER", "OUTER",
    "CROSS", "NATURAL", "HAVING", "UNION", "SELECT",
];

/// What is being completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Context {
    /// A table or view name.
    Tables,
    /// A column of a table the statement uses.
    Columns,
    /// A column of the table or alias named before the dot.
    Qualified(String),
    /// A keyword or a function.
    Keywords,
}

/// The word before the cursor and the context it is completed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected {
    /// The identifier typed so far (may be empty).
    pub word: String,
    /// What it completes.
    pub context: Context,
}

/// An open completion popup: the candidates, those that match the word, and the selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// Every candidate for the context.
    pub items: Vec<Item>,
    /// Indices into `items` that match the word, best first.
    pub shown: Vec<usize>,
    /// Position in `shown` of the highlighted candidate.
    pub selected: usize,
    /// Character index in the editor text where the word begins.
    pub start: usize,
}

/// A table of the statement, with its alias when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub name: String,
    pub alias: Option<String>,
}

/// One candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Shown and matched.
    pub label: String,
    /// Shown after the label: `table`, `column · TEXT`, `keyword`, `function`.
    pub detail: String,
    /// Written into the editor when accepted.
    pub insert: String,
}

/// Characters of an identifier.
pub fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Decides the completion context from the text before the cursor, in the current statement.
pub fn detect(before: &str) -> Detected {
    let statement = before.rsplit(';').next().unwrap_or(before);
    let word: String = statement
        .chars()
        .rev()
        .take_while(|c| is_word(*c))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let rest = &statement[..statement.len() - word.len()];
    if let Some(head) = rest.strip_suffix('.') {
        let qualifier: String = head
            .chars()
            .rev()
            .take_while(|c| is_word(*c))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let context = if qualifier.is_empty() {
            Context::Keywords
        } else {
            Context::Qualified(qualifier)
        };
        return Detected { word, context };
    }
    let context = match last_keyword(rest).as_deref() {
        Some(k) if TABLE_KEYWORDS.contains(&k) => Context::Tables,
        Some(k) if COLUMN_KEYWORDS.contains(&k) => Context::Columns,
        _ => Context::Keywords,
    };
    Detected { word, context }
}

/// The last word of `text` that is a keyword, upper case. Strings and comments are skipped.
fn last_keyword(text: &str) -> Option<String> {
    tokens(text)
        .into_iter()
        .rev()
        .map(|t| t.to_ascii_uppercase())
        .find(|t| KEYWORDS.contains(&t.as_str()))
}

/// Words of `sql` (identifiers and quoted names, dots included), without strings and comments.
/// Quotes are removed from quoted names. Punctuation other than `.` and `,` is dropped; commas
/// come out as `,`.
fn tokens(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                i += 1;
            }
            i += 1;
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == '"' || c == '`' || c == '[' {
            let close = if c == '[' { ']' } else { c };
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i] != close {
                i += 1;
            }
            out.push(chars[start..i.min(chars.len())].iter().collect());
            i += 1;
        } else if is_word(c) || c == '.' {
            let start = i;
            while i < chars.len() && (is_word(chars[i]) || chars[i] == '.') {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
        } else {
            if c == ',' {
                out.push(",".to_string());
            }
            i += 1;
        }
    }
    out
}

/// The table references of a statement: names after FROM and JOIN (and after commas in a FROM
/// list), each with its alias when one follows.
pub fn table_refs(statement: &str) -> Vec<TableRef> {
    let mut out: Vec<TableRef> = Vec::new();
    let mut expect_table = false;
    let mut in_from = false;
    let mut after_table = false;
    for token in tokens(statement) {
        let upper = token.to_ascii_uppercase();
        if token == "," {
            if in_from {
                expect_table = true;
            }
            after_table = false;
            continue;
        }
        if after_table {
            after_table = false;
            if upper == "AS" {
                after_table = true;
                continue;
            }
            if !CLAUSE_WORDS.contains(&upper.as_str()) && !KEYWORDS.contains(&upper.as_str()) {
                if let Some(last) = out.last_mut() {
                    last.alias = Some(token);
                }
                continue;
            }
        }
        if upper == "FROM" || upper == "JOIN" {
            expect_table = true;
            in_from = upper == "FROM";
            continue;
        }
        if expect_table {
            expect_table = false;
            if !KEYWORDS.contains(&upper.as_str()) {
                let name = token.rsplit('.').next().unwrap_or(&token).to_string();
                out.push(TableRef { name, alias: None });
                after_table = true;
                continue;
            }
        }
        if CLAUSE_WORDS.contains(&upper.as_str()) {
            in_from = false;
        }
    }
    out
}

/// Candidates for `context`. Columns come from the tables of `refs`; without any table the
/// keywords and functions are offered instead.
pub fn candidates(context: &Context, schema: Option<&Schema>, refs: &[TableRef]) -> Vec<Item> {
    match context {
        Context::Tables => schema
            .map(|s| {
                s.tables
                    .iter()
                    .map(|t| Item {
                        label: t.name.clone(),
                        detail: match t.kind {
                            crate::schema::TableKind::Table => "table".into(),
                            crate::schema::TableKind::View => "view".into(),
                        },
                        insert: t.name.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        Context::Columns if !refs.is_empty() => {
            let mut out: Vec<Item> = Vec::new();
            for table_ref in refs {
                for item in table_columns(schema, &table_ref.name) {
                    if !out.iter().any(|o| o.label == item.label) {
                        out.push(item);
                    }
                }
            }
            out
        }
        Context::Qualified(qualifier) => {
            let named = refs.iter().find(|r| {
                r.alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(qualifier))
                    || r.name.eq_ignore_ascii_case(qualifier)
            });
            let table = named.map_or(qualifier.as_str(), |r| r.name.as_str());
            table_columns(schema, table)
        }
        Context::Columns | Context::Keywords => keywords_and_functions(),
    }
}

fn table_columns(schema: Option<&Schema>, table: &str) -> Vec<Item> {
    let Some(table) = schema.and_then(|s| s.table(table)) else {
        return Vec::new();
    };
    table
        .columns
        .iter()
        .map(|c| Item {
            label: c.name.clone(),
            detail: if c.decl_type.is_empty() {
                "column".into()
            } else {
                format!("column · {}", c.decl_type)
            },
            insert: c.name.clone(),
        })
        .collect()
}

fn keywords_and_functions() -> Vec<Item> {
    KEYWORDS
        .iter()
        .map(|k| Item {
            label: (*k).to_string(),
            detail: "keyword".into(),
            insert: (*k).to_string(),
        })
        .chain(FUNCTIONS.iter().map(|f| Item {
            label: (*f).to_string(),
            detail: "function".into(),
            insert: format!("{f}("),
        }))
        .collect()
}

/// Indices of the items matching `word`, best match first; every item in order when the word
/// is empty. Matching ignores case.
pub fn rank(items: &[Item], word: &str) -> Vec<usize> {
    if word.is_empty() {
        return (0..items.len()).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(word, CaseMatching::Ignore, Normalization::Smart);
    let mut scratch = Vec::new();
    let mut scored: Vec<(u32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let haystack = Utf32Str::new(&item.label, &mut scratch);
            pattern
                .score(haystack, &mut matcher)
                .map(|score| (score, index))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, index)| index).collect()
}

/// The popup on the pane: opening it for the cursor, refiltering as the word grows, accepting.
impl SqlPane {
    /// Opens the completion popup of the active console for the cursor. Nothing opens when no
    /// candidate matches the word.
    pub(super) fn complete_open(&mut self) {
        let ai = self.active;
        let schema = self
            .active_conn()
            .and_then(|ci| self.conns[ci].schema.as_ref());
        let console = &mut self.consoles[ai];
        let cursor = console.editor.char_index(console.editor.cursor);
        let before = console.editor.rope.slice(..cursor).to_string();
        let detected = detect(&before);
        let statement = console.statement_text().unwrap_or_default();
        let refs = table_refs(&statement);
        let items = candidates(&detected.context, schema, &refs);
        let shown = rank(&items, &detected.word);
        console.complete = (!shown.is_empty()).then(|| Completion {
            items,
            shown,
            selected: 0,
            start: cursor - detected.word.chars().count(),
        });
    }

    /// Ranks the candidates again for the word typed since the popup opened. Closes the popup
    /// when the cursor left the word or nothing matches.
    pub(super) fn complete_refilter(&mut self) {
        let ai = self.active;
        let console = &mut self.consoles[ai];
        let cursor = console.editor.char_index(console.editor.cursor);
        let Some(c) = console.complete.as_mut() else {
            return;
        };
        if cursor < c.start {
            console.complete = None;
            return;
        }
        let word = console.editor.rope.slice(c.start..cursor).to_string();
        if !word.chars().all(is_word) {
            console.complete = None;
            return;
        }
        c.shown = rank(&c.items, &word);
        c.selected = c.selected.min(c.shown.len().saturating_sub(1));
        if c.shown.is_empty() {
            console.complete = None;
        }
    }

    /// Moves the highlight of the popup by `delta`, wrapping at the ends.
    pub(super) fn complete_move(&mut self, delta: isize) {
        let console = &mut self.consoles[self.active];
        if let Some(c) = console.complete.as_mut() {
            let len = c.shown.len() as isize;
            if len > 0 {
                c.selected = (c.selected as isize + delta).rem_euclid(len) as usize;
            }
        }
    }

    /// Writes the highlighted candidate over the word and closes the popup.
    pub(super) fn complete_accept(&mut self) {
        let console = &mut self.consoles[self.active];
        let Some(c) = console.complete.take() else {
            return;
        };
        let Some(&index) = c.shown.get(c.selected) else {
            return;
        };
        let insert = c.items[index].insert.clone();
        let cursor = console.editor.char_index(console.editor.cursor);
        console
            .editor
            .replace_char_ranges(&[(c.start..cursor, insert)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, OpenOptions, SqliteDb};
    use crate::demo;

    fn demo_schema() -> (std::path::PathBuf, Schema) {
        let path = crate::testutil::temp_path("complete");
        demo::populate_sqlite(&path).unwrap();
        let mut db = SqliteDb::open(&path, OpenOptions::default()).unwrap();
        let schema = db.schema().unwrap();
        (path, schema)
    }

    #[test]
    fn the_context_follows_the_keyword_before_the_word() {
        assert_eq!(
            detect("SELECT * FROM iss"),
            Detected {
                word: "iss".into(),
                context: Context::Tables
            }
        );
        assert_eq!(detect("select * from users join ").context, Context::Tables);
        assert_eq!(detect("INSERT INTO ").context, Context::Tables);
        assert_eq!(detect("UPDATE ").context, Context::Tables);
        assert_eq!(detect("SELECT ti").context, Context::Columns);
        assert_eq!(detect("SELECT a, ").context, Context::Columns);
        assert_eq!(
            detect("SELECT * FROM t WHERE x = 1 AND ").context,
            Context::Columns
        );
        assert_eq!(
            detect("SELECT * FROM t ORDER BY ").context,
            Context::Columns
        );
        assert_eq!(detect("SELECT * FROM t LIMIT ").context, Context::Keywords);
        assert_eq!(detect("").context, Context::Keywords);
        assert_eq!(
            detect("SELECT i.ti").context,
            Context::Qualified("i".into())
        );
    }

    #[test]
    fn only_the_current_statement_counts() {
        assert_eq!(
            detect("SELECT * FROM users; SEL").context,
            Context::Keywords
        );
        assert_eq!(
            detect("SELECT * FROM users; SELECT ").context,
            Context::Columns
        );
    }

    #[test]
    fn strings_and_comments_do_not_set_the_context() {
        assert_eq!(
            detect("SELECT 'FROM x' ").context,
            Context::Columns,
            "the last keyword is SELECT"
        );
        assert_eq!(detect("-- from\nLIMIT ").context, Context::Keywords);
    }

    #[test]
    fn table_references_carry_aliases() {
        let refs = table_refs(
            "SELECT i.id, u.name FROM issues AS i JOIN users u ON u.name = i.assignee WHERE 1",
        );
        assert_eq!(
            refs,
            vec![
                TableRef {
                    name: "issues".into(),
                    alias: Some("i".into())
                },
                TableRef {
                    name: "users".into(),
                    alias: Some("u".into())
                },
            ]
        );
        let list = table_refs("select * from a, b c, \"d\" order by 1");
        assert_eq!(list.len(), 3);
        assert_eq!(list[1].alias.as_deref(), Some("c"));
        assert_eq!(list[2].name, "d");
        assert!(table_refs("SELECT 1").is_empty());
    }

    #[test]
    fn tables_columns_and_qualified_columns_come_from_the_schema() {
        let (path, schema) = demo_schema();
        let tables = candidates(&Context::Tables, Some(&schema), &[]);
        let names: Vec<&str> = tables.iter().map(|i| i.label.as_str()).collect();
        assert!(names.contains(&"issues") && names.contains(&"users"));

        let refs = table_refs("SELECT  FROM issues i JOIN users u ON 1");
        let columns = candidates(&Context::Columns, Some(&schema), &refs);
        let labels: Vec<&str> = columns.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"title") && labels.contains(&"email"));
        assert!(columns.iter().any(|i| i.detail == "column · TEXT"));

        let qualified = candidates(&Context::Qualified("i".into()), Some(&schema), &refs);
        let labels: Vec<&str> = qualified.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"title") && !labels.contains(&"email"));
        let by_name = candidates(&Context::Qualified("users".into()), Some(&schema), &[]);
        assert!(by_name.iter().any(|i| i.label == "email"));

        let no_refs = candidates(&Context::Columns, Some(&schema), &[]);
        assert!(no_refs.iter().any(|i| i.label == "SELECT"));
        crate::testutil::remove(&path);
    }

    #[test]
    fn functions_and_keywords_are_offered_and_ranked() {
        let items = candidates(&Context::Keywords, None, &[]);
        assert!(items
            .iter()
            .any(|i| i.label == "group_concat" && i.insert == "group_concat("));
        let order = rank(&items, "group_c");
        assert_eq!(items[order[0]].label, "group_concat");
        let order = rank(&items, "sel");
        assert_eq!(items[order[0]].label, "SELECT");
        assert_eq!(rank(&items, "").len(), items.len());
        assert!(rank(&items, "zzzz").is_empty());
    }
}
