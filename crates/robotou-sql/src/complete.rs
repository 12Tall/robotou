//! Autocomplete for the SQL draft: what is being completed at the cursor (a table, a column of
//! the statement's tables, a column of one table or alias, or a keyword or function) and the
//! candidates. Ported from draft PR #8 (`pane/complete.rs`); the editor's completion popup
//! shows, ranks and inserts them. The schema comes from one read-only query ([`SCHEMA_QUERY`]),
//! which the worker runs itself after opening and after statements that change the schema
//! ([`crate::Event::Schema`]).

use crate::split;
use crate::{Cell, QueryResult};

/// Keywords offered in a keyword context, and that end a name.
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
    "RIGHT",
    "FULL",
    "INNER",
    "OUTER",
    "CROSS",
    "NATURAL",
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
    "TRIGGER",
    "DROP",
    "ALTER",
    "UNION",
    "ALL",
    "EXCEPT",
    "INTERSECT",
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
    "RETURNING",
];

/// SQLite functions offered after the keywords.
pub const FUNCTIONS: &[&str] = &[
    "abs",
    "avg",
    "changes",
    "coalesce",
    "count",
    "date",
    "datetime",
    "group_concat",
    "hex",
    "ifnull",
    "iif",
    "instr",
    "json_extract",
    "julianday",
    "last_insert_rowid",
    "length",
    "lower",
    "ltrim",
    "max",
    "min",
    "nullif",
    "printf",
    "random",
    "replace",
    "round",
    "rtrim",
    "strftime",
    "substr",
    "sum",
    "time",
    "total",
    "trim",
    "typeof",
    "unicode",
    "upper",
    "zeroblob",
];

/// Keywords after which a table name is expected.
const TABLE_KEYWORDS: &[&str] = &["FROM", "JOIN", "INTO", "UPDATE", "TABLE"];
/// Keywords after which a column of the statement is expected.
const COLUMN_KEYWORDS: &[&str] = &[
    "SELECT",
    "WHERE",
    "SET",
    "ON",
    "AND",
    "OR",
    "BY",
    "HAVING",
    "DISTINCT",
    "WHEN",
    "THEN",
    "ELSE",
    "RETURNING",
];
/// Words that end the table list of a FROM clause.
const CLAUSE_WORDS: &[&str] = &[
    "WHERE",
    "GROUP",
    "ORDER",
    "LIMIT",
    "ON",
    "USING",
    "JOIN",
    "LEFT",
    "RIGHT",
    "FULL",
    "INNER",
    "OUTER",
    "CROSS",
    "NATURAL",
    "HAVING",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "SELECT",
    "SET",
    "RETURNING",
];

/// Tables and views with their columns, one row per column: table, type, column, declared
/// type, place in the primary key, the foreign key it is part of (`table.column`), and whether
/// an index covers it.
pub const SCHEMA_QUERY: &str = "SELECT s.name, s.type, c.name, c.type, c.pk, \
     (SELECT f.\"table\" || coalesce('.' || f.\"to\", '') \
        FROM pragma_foreign_key_list(s.name) AS f WHERE f.\"from\" = c.name LIMIT 1), \
     EXISTS (SELECT 1 FROM pragma_index_list(s.name) AS il, pragma_index_info(il.name) AS ii \
        WHERE ii.name = c.name) \
     FROM sqlite_schema AS s LEFT JOIN pragma_table_info(s.name) AS c \
     WHERE s.type IN ('table', 'view') AND s.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
     ORDER BY s.name, c.cid";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schema {
    pub tables: Vec<Table>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub name: String,
    pub view: bool,
    pub columns: Vec<Column>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// The declared type; empty when none.
    pub decl: String,
    /// Place in the primary key, from 1; 0 when not in it.
    pub pk: i64,
    /// The foreign key it is part of: `table.column` (or `table` for its primary key).
    pub references: Option<String>,
    /// An index covers it.
    pub indexed: bool,
}

impl Schema {
    /// The schema [`SCHEMA_QUERY`] returned. Rows whose names were cut are skipped.
    pub fn from_result(result: &QueryResult) -> Self {
        let text = |cell: Option<&Cell>| match cell {
            Some(Cell::Text {
                text,
                truncated: false,
            }) => Some(text.clone()),
            _ => None,
        };
        let mut tables: Vec<Table> = Vec::new();
        for row in &result.rows {
            let Some(name) = text(row.first()) else {
                continue;
            };
            if tables.last().is_none_or(|t| t.name != name) {
                tables.push(Table {
                    view: text(row.get(1)).as_deref() == Some("view"),
                    name,
                    columns: Vec::new(),
                });
            }
            if let Some(name) = text(row.get(2)) {
                let integer = |i: usize| match row.get(i) {
                    Some(Cell::Integer(n)) => *n,
                    _ => 0,
                };
                let column = Column {
                    name,
                    decl: text(row.get(3)).unwrap_or_default(),
                    pk: integer(4),
                    references: text(row.get(5)),
                    indexed: integer(6) != 0,
                };
                tables.last_mut().expect("pushed").columns.push(column);
            }
        }
        Self { tables }
    }

    fn table(&self, name: &str) -> Option<&Table> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }
}

/// One candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Shown and matched.
    pub label: String,
    /// `table`, `view`, `column`, `keyword`, `function`.
    pub kind: &'static str,
    /// A column's declared type.
    pub detail: String,
    /// Written over the word typed so far.
    pub insert: String,
}

/// What is being completed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Context {
    Tables,
    Columns,
    /// A column of the table or alias named before the dot.
    Qualified(String),
    Keywords,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// True when a statement the user ran may have changed the tables or columns, so the schema
/// should be read again: CREATE, ALTER, DROP, and ROLLBACK (which can undo them).
pub fn changes_schema(sql: &str) -> bool {
    let first: String = crate::database::skip_leading_comments(sql)
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    ["create", "alter", "drop", "rollback"]
        .iter()
        .any(|k| first.eq_ignore_ascii_case(k))
}

/// Candidates at byte `cursor` of the draft `sql`, in a sensible order (the editor ranks them
/// against the word typed). Only the statement the cursor is in is read.
pub fn complete(schema: &Schema, sql: &str, cursor: usize) -> Vec<Item> {
    let cursor = cursor.min(sql.len());
    let statements = split::split(sql);
    // The statement the cursor is in. One without its `;` yet runs on to the next statement
    // (or the end), since the cursor is usually where it is being typed; after a `;` and
    // before the next statement, a new one starts.
    let mut range = None;
    for (i, s) in statements.iter().enumerate() {
        let next = statements.get(i + 1).map_or(sql.len(), |n| n.range.start);
        let (end, open) = if s.text.ends_with(';') {
            (s.range.end, false)
        } else {
            (next, true)
        };
        if s.range.start <= cursor && (cursor < end || (open && cursor == end)) {
            range = Some(s.range.start..end);
            break;
        }
        if s.range.end <= cursor && cursor <= next {
            range = Some(s.range.end..next);
        }
    }
    let range = range.unwrap_or_else(|| {
        let end = statements.first().map_or(sql.len(), |s| s.range.start);
        0..end.max(cursor)
    });
    let context = detect(&sql[range.start..cursor]);
    let refs = table_refs(&sql[range]);
    candidates(&context, schema, &refs)
}

/// The context of the word that ends `before`.
fn detect(before: &str) -> Context {
    let rest = before.trim_end_matches(is_word);
    if let Some(head) = rest.strip_suffix('.') {
        let qualifier = &head[head.trim_end_matches(is_word).len()..];
        return if qualifier.is_empty() {
            Context::Keywords
        } else {
            Context::Qualified(qualifier.to_string())
        };
    }
    let last = tokens(rest)
        .into_iter()
        .rev()
        .map(|t| t.to_ascii_uppercase())
        .find(|t| KEYWORDS.contains(&t.as_str()));
    match last.as_deref() {
        Some(k) if TABLE_KEYWORDS.contains(&k) => Context::Tables,
        Some(k) if COLUMN_KEYWORDS.contains(&k) => Context::Columns,
        _ => Context::Keywords,
    }
}

/// Words of `sql` (names, dotted names, quoted names without their quotes) and commas, without
/// strings and comments.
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

/// A table of the statement and its alias.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TableRef {
    name: String,
    alias: Option<String>,
}

/// The tables after FROM, JOIN, UPDATE and INTO (and after commas in a FROM list), each with
/// the alias that follows it.
fn table_refs(statement: &str) -> Vec<TableRef> {
    let mut out: Vec<TableRef> = Vec::new();
    let mut expect_table = false;
    let mut in_from = false;
    let mut after_table = false;
    for token in tokens(statement) {
        let upper = token.to_ascii_uppercase();
        if token == "," {
            expect_table = in_from;
            after_table = false;
            continue;
        }
        if after_table {
            after_table = false;
            if upper == "AS" {
                after_table = true;
                continue;
            }
            if !KEYWORDS.contains(&upper.as_str()) {
                if let Some(last) = out.last_mut() {
                    last.alias = Some(token);
                }
                continue;
            }
        }
        if matches!(upper.as_str(), "FROM" | "JOIN" | "UPDATE" | "INTO") {
            expect_table = true;
            in_from = upper == "FROM" || (upper == "JOIN" && in_from);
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
        if CLAUSE_WORDS.contains(&upper.as_str()) && upper != "JOIN" {
            in_from = false;
        }
    }
    out
}

/// `name` as written in SQL: bare when it is a plain name and not a keyword, else quoted.
pub fn ident(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(name));
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn candidates(context: &Context, schema: &Schema, refs: &[TableRef]) -> Vec<Item> {
    match context {
        Context::Tables => schema
            .tables
            .iter()
            .map(|t| Item {
                label: t.name.clone(),
                kind: if t.view { "view" } else { "table" },
                detail: String::new(),
                insert: ident(&t.name),
            })
            .collect(),
        Context::Columns if !refs.is_empty() => {
            let mut out: Vec<Item> = Vec::new();
            for table in refs {
                for item in columns(schema, &table.name) {
                    if !out.iter().any(|o| o.label == item.label) {
                        out.push(item);
                    }
                }
            }
            out.extend(keywords_and_functions());
            out
        }
        Context::Qualified(qualifier) => {
            let table = refs
                .iter()
                .find(|r| {
                    r.alias
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(qualifier))
                })
                .map_or(qualifier.as_str(), |r| r.name.as_str());
            columns(schema, table)
        }
        Context::Columns | Context::Keywords => keywords_and_functions(),
    }
}

fn columns(schema: &Schema, table: &str) -> Vec<Item> {
    schema
        .table(table)
        .map(|t| {
            t.columns
                .iter()
                .map(|c| Item {
                    label: c.name.clone(),
                    kind: "column",
                    detail: c.decl.clone(),
                    insert: ident(&c.name),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn keywords_and_functions() -> Vec<Item> {
    KEYWORDS
        .iter()
        .map(|k| Item {
            label: (*k).to_string(),
            kind: "keyword",
            detail: String::new(),
            insert: (*k).to_string(),
        })
        .chain(FUNCTIONS.iter().map(|f| Item {
            label: (*f).to_string(),
            kind: "function",
            detail: String::new(),
            insert: format!("{f}("),
        }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Schema {
        let table = |name: &str, view: bool, columns: &[(&str, &str)]| Table {
            name: name.into(),
            view,
            columns: columns
                .iter()
                .map(|(n, t)| Column {
                    name: n.to_string(),
                    decl: t.to_string(),
                    ..Column::default()
                })
                .collect(),
        };
        Schema {
            tables: vec![
                table("users", false, &[("id", "INTEGER"), ("name", "TEXT")]),
                table(
                    "issues",
                    false,
                    &[("id", "INTEGER"), ("title", ""), ("order", "")],
                ),
                table("my table", true, &[("x", "")]),
            ],
        }
    }

    /// Labels of the candidates with `|` as the cursor.
    fn labels(sql: &str) -> Vec<String> {
        let cursor = sql.find('|').unwrap();
        let sql = sql.replace('|', "");
        complete(&schema(), &sql, cursor)
            .into_iter()
            .map(|i| i.label)
            .collect()
    }

    #[test]
    fn tables_after_from_join_update_and_into() {
        for sql in [
            "SELECT * FROM |",
            "SELECT * FROM users u JOIN is|",
            "UPDATE |",
            "INSERT INTO us|",
        ] {
            assert_eq!(labels(sql), ["users", "issues", "my table"], "{sql}");
        }
        let items = complete(&schema(), "SELECT * FROM my", 16);
        assert_eq!(items[2].insert, "\"my table\"");
        assert_eq!(items[2].kind, "view");
    }

    #[test]
    fn columns_of_the_statement_and_of_one_alias() {
        // Tables after the cursor count: the FROM usually comes later.
        let all = labels("SELECT | FROM users u, issues i WHERE 1");
        assert_eq!(all[..4], ["id", "name", "title", "order"]);
        assert!(all.contains(&"SELECT".to_string()), "keywords follow");
        assert_eq!(
            labels("SELECT i.| FROM users u JOIN issues AS i"),
            ["id", "title", "order"]
        );
        assert_eq!(labels("SELECT users.na| FROM users"), ["id", "name"]);
        let order = complete(&schema(), "SELECT i. FROM issues i", 9);
        assert_eq!(order[2].insert, "\"order\"", "a keyword is quoted");
        assert!(labels("SELECT x.| FROM users").is_empty(), "unknown alias");
        // No table yet: keywords and functions.
        assert_eq!(labels("SELECT |")[0], "SELECT");
        let count = complete(&schema(), "SELECT cou", 10)
            .into_iter()
            .find(|i| i.label == "count")
            .unwrap();
        assert_eq!(count.insert, "count(");
    }

    #[test]
    fn only_the_statement_at_the_cursor_counts_and_strings_do_not() {
        let sql = "SELECT * FROM users; SELECT | FROM issues; SELECT 'FROM x' ";
        assert_eq!(labels(sql)[..3], ["id", "title", "order"]);
        // After a finished statement, a new one starts.
        assert_eq!(labels("SELECT * FROM users; |")[0], "SELECT");
        assert_eq!(labels("SELECT 'from |")[0], "SELECT");
        assert_eq!(labels("SELECT 1 -- FROM\n, |")[0], "SELECT");
    }

    #[test]
    fn the_schema_is_read_and_schema_changes_are_spotted() {
        let text = |t: &str| Cell::Text {
            text: t.into(),
            truncated: false,
        };
        let result = QueryResult {
            columns: vec![],
            rows: vec![
                vec![
                    text("a"),
                    text("table"),
                    text("x"),
                    text("INT"),
                    Cell::Integer(1),
                    Cell::Null,
                    Cell::Integer(1),
                ],
                vec![
                    text("a"),
                    text("table"),
                    text("y"),
                    text(""),
                    Cell::Integer(0),
                    text("b.id"),
                    Cell::Integer(0),
                ],
                vec![text("v"), text("view"), text("z"), Cell::Null],
                vec![text("e"), text("table"), Cell::Null, Cell::Null],
            ],
            truncated: false,
            affected_rows: 0,
            elapsed: std::time::Duration::ZERO,
        };
        let schema = Schema::from_result(&result);
        assert_eq!(schema.tables.len(), 3);
        assert_eq!(
            schema.tables[0].columns,
            [
                Column {
                    name: "x".into(),
                    decl: "INT".into(),
                    pk: 1,
                    references: None,
                    indexed: true,
                },
                Column {
                    name: "y".into(),
                    references: Some("b.id".into()),
                    ..Column::default()
                },
            ]
        );
        assert!(schema.tables[1].view);
        assert!(schema.tables[2].columns.is_empty());
        for sql in [
            "create table t(x)",
            "  -- c\nDROP VIEW v",
            "ALTER TABLE t ADD y",
            "ROLLBACK",
        ] {
            assert!(changes_schema(sql), "{sql}");
        }
        for sql in ["SELECT 1", "INSERT INTO t VALUES (1)", "-- create"] {
            assert!(!changes_schema(sql), "{sql}");
        }
    }
}
