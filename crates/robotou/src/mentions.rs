//! `@` mentions in agent messages. `@file <path>`, `@selection`, `@problems`, `@terminal`, `@page` and `@sql`
//! attach text to the message: the user sees each one as a chip, and the model gets the text as an
//! extra block. The app supplies the data through [`Sources`]; this module only finds and formats it.

use robotou_core::{PageSnapshot, SqlSnapshot};

/// Largest file `@file` attaches.
pub const MAX_FILE_BYTES: u64 = 200 * 1024;
/// Lines `@terminal` attaches, the most recent ones.
pub const TERMINAL_LINES: usize = 200;
/// Largest page `@page` attaches, in bytes of its title, URL and text.
pub const MAX_PAGE_BYTES: usize = 200 * 1024;
/// Longest title shown in a `@page` chip.
const CHIP_TITLE_CHARS: usize = 40;

/// Where the mentions get their text.
pub trait Sources {
    /// The text of a file of the project, `path` relative to the files root.
    fn file(&self, path: &str) -> Result<String, String>;
    /// The selected text of the last focused editor, if any.
    fn selection(&self) -> Option<String>;
    /// One line per problem, already formatted.
    fn problems(&self) -> String;
    /// The recent output of the active terminal session, if there is one.
    fn terminal(&self) -> Option<String>;
    /// The page the web tab shows, if one is loaded.
    fn page(&self) -> Option<PageSnapshot>;
    /// The active SQL console: its statement and the first rows of its last result.
    fn sql(&self) -> Option<SqlSnapshot>;
}

/// Attachments of a message as `(label, text)`. The label is the chip text, for example
/// `@file src/main.rs · 120 lines`.
pub type Attachments = Vec<(String, String)>;

/// Finds the mentions of `text` and reads their data. A mention that cannot be read fails the
/// whole message, so the user can fix it before sending. The same mention is attached once.
pub fn expand(text: &str, sources: &dyn Sources) -> Result<Attachments, String> {
    let mut out: Attachments = Vec::new();
    let mut words = text.split_whitespace();
    while let Some(word) = words.next() {
        let (label, body) = match word {
            "@file" => {
                let path = words
                    .next()
                    .ok_or_else(|| "usage: @file <path>".to_string())?;
                let body = sources.file(path)?;
                (
                    format!("@file {path} · {}", lines_label(count_lines(&body))),
                    body,
                )
            }
            "@selection" => {
                let body = sources
                    .selection()
                    .ok_or_else(|| "no selection: select text in an editor first".to_string())?;
                (
                    format!("@selection · {}", lines_label(count_lines(&body))),
                    body,
                )
            }
            "@problems" => {
                let body = sources.problems();
                let body = if body.is_empty() {
                    "no problems".to_string()
                } else {
                    body
                };
                let items = if body == "no problems" {
                    0
                } else {
                    count_lines(&body)
                };
                (format!("@problems · {items} items"), body)
            }
            "@terminal" => {
                let body = sources
                    .terminal()
                    .ok_or_else(|| "no terminal session to read".to_string())?;
                (
                    format!("@terminal · {}", lines_label(count_lines(&body))),
                    body,
                )
            }
            "@sql" => {
                let snapshot = sources.sql().ok_or_else(|| {
                    "no SQL console to attach: connect to a database in the sql tab first"
                        .to_string()
                })?;
                let label = format!("@sql {} · {} rows", snapshot.conn, snapshot.rows);
                (label, sql_body(&snapshot))
            }
            "@page" => {
                let page = sources.page().ok_or_else(|| {
                    "no page to attach: open a page in the web tab first".to_string()
                })?;
                let label = format!(
                    "@page {} · {}",
                    cut_title(&page.title),
                    lines_label(count_lines(&page.text))
                );
                (label, page_body(&page))
            }
            _ => continue,
        };
        if !out.iter().any(|(l, _)| *l == label) {
            out.push((label, body));
        }
    }
    Ok(out)
}

/// The statement of an SQL console, then its last result as a Markdown table.
fn sql_body(sql: &SqlSnapshot) -> String {
    let result = if sql.markdown.is_empty() {
        "(no result yet)".to_string()
    } else {
        sql.markdown.clone()
    };
    format!(
        "Connection: {}\n\nStatement:\n```sql\n{}\n```\n\nLast result (first {} rows):\n{}",
        sql.conn, sql.statement, sql.rows, result
    )
}

/// The title and URL of a page, then its text, cut to [`MAX_PAGE_BYTES`].
fn page_body(page: &PageSnapshot) -> String {
    let full = format!("{}\n{}\n\n{}", page.title, page.url, page.text);
    if full.len() <= MAX_PAGE_BYTES {
        return full;
    }
    let mut end = MAX_PAGE_BYTES;
    while !full.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… page cut at 200 KB", &full[..end])
}

/// The title as it fits in a chip.
fn cut_title(title: &str) -> String {
    let title = title.trim();
    if title.chars().count() <= CHIP_TITLE_CHARS {
        return title.to_string();
    }
    let head: String = title.chars().take(CHIP_TITLE_CHARS - 1).collect();
    format!("{head}…")
}

/// Number of lines in `text`; an empty text has none.
pub fn count_lines(text: &str) -> usize {
    text.lines().count()
}

/// `1 line`, `3 lines`.
fn lines_label(n: usize) -> String {
    if n == 1 {
        "1 line".to_string()
    } else {
        format!("{n} lines")
    }
}

/// Reads a file of the project for `@file`: refused when it is larger than [`MAX_FILE_BYTES`].
pub fn read_limited(path: &std::path::Path, label: &str) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read {label}: {e}"))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("{label} is larger than 200 KB"));
    }
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {label}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        selection: Option<String>,
        terminal: Option<String>,
        problems: String,
        page: Option<PageSnapshot>,
        sql: Option<SqlSnapshot>,
    }

    impl Sources for Fake {
        fn file(&self, path: &str) -> Result<String, String> {
            match path {
                "src/main.rs" => Ok("fn main() {}\n".into()),
                other => Err(format!("cannot read {other}: not found")),
            }
        }
        fn selection(&self) -> Option<String> {
            self.selection.clone()
        }
        fn problems(&self) -> String {
            self.problems.clone()
        }
        fn terminal(&self) -> Option<String> {
            self.terminal.clone()
        }
        fn page(&self) -> Option<PageSnapshot> {
            self.page.clone()
        }
        fn sql(&self) -> Option<SqlSnapshot> {
            self.sql.clone()
        }
    }

    fn none() -> Fake {
        Fake {
            sql: None,
            selection: None,
            terminal: None,
            problems: String::new(),
            page: None,
        }
    }

    fn page(text: &str) -> PageSnapshot {
        PageSnapshot {
            title: "Fixture".into(),
            url: "http://127.0.0.1/".into(),
            text: text.into(),
        }
    }

    #[test]
    fn page_mentions_attach_title_url_and_text_as_one_chip() {
        let fake = Fake {
            sql: None,
            page: Some(page("Hello\nworld")),
            ..none()
        };
        let got = expand("read @page please", &fake).unwrap();
        assert_eq!(
            got,
            vec![(
                "@page Fixture · 2 lines".to_string(),
                "Fixture\nhttp://127.0.0.1/\n\nHello\nworld".to_string()
            )]
        );
        let err = expand("@page", &none()).unwrap_err();
        assert!(err.contains("open a page in the web tab"), "{err}");
    }

    #[test]
    fn long_pages_are_cut_to_the_limit_and_long_titles_in_the_chip() {
        let big = "é".repeat(MAX_PAGE_BYTES);
        let fake = Fake {
            sql: None,
            page: Some(PageSnapshot {
                title: "t".repeat(60),
                ..page(&big)
            }),
            ..none()
        };
        let got = expand("@page", &fake).unwrap();
        assert!(got[0].1.len() <= MAX_PAGE_BYTES + 40, "{}", got[0].1.len());
        assert!(got[0].1.ends_with("… page cut at 200 KB"));
        assert_eq!(got[0].0, format!("@page {}… · 1 line", "t".repeat(39)));
    }

    #[test]
    fn file_mentions_become_labelled_attachments() {
        let got = expand("look at @file src/main.rs please", &none()).unwrap();
        assert_eq!(
            got,
            vec![(
                "@file src/main.rs · 1 line".to_string(),
                "fn main() {}\n".to_string()
            )]
        );
    }

    #[test]
    fn missing_file_fails_the_message() {
        let err = expand("@file nope.rs", &none()).unwrap_err();
        assert!(err.contains("cannot read nope.rs"), "{err}");
        assert!(expand("@file", &none()).unwrap_err().starts_with("usage"));
    }

    #[test]
    fn selection_and_terminal_need_their_sources() {
        assert!(expand("@selection", &none())
            .unwrap_err()
            .contains("no selection"));
        assert!(expand("@terminal", &none())
            .unwrap_err()
            .contains("no terminal session"));
        let fake = Fake {
            sql: None,
            selection: Some("a\nb".into()),
            terminal: Some("$ echo hi\nhi".into()),
            problems: String::new(),
            page: None,
        };
        let got = expand("@selection @terminal", &fake).unwrap();
        assert_eq!(got[0].0, "@selection · 2 lines");
        assert_eq!(got[1].0, "@terminal · 2 lines");
        assert_eq!(
            expand(
                "@selection",
                &Fake {
                    sql: None,
                    selection: Some("x".into()),
                    ..none()
                }
            )
            .unwrap()[0]
                .0,
            "@selection · 1 line"
        );
        assert_eq!(got[1].1, "$ echo hi\nhi");
    }

    #[test]
    fn problems_without_any_say_so() {
        let got = expand("@problems", &none()).unwrap();
        assert_eq!(
            got,
            vec![("@problems · 0 items".to_string(), "no problems".to_string())]
        );
        let fake = Fake {
            sql: None,
            problems: "a.rs:1:1: error: x\nb.rs:2:2: warning: y".into(),
            ..none()
        };
        let got = expand("@problems", &fake).unwrap();
        assert_eq!(got[0].0, "@problems · 2 items");
    }

    #[test]
    fn a_mention_is_attached_once_and_plain_text_is_ignored() {
        let got = expand("@file src/main.rs and @file src/main.rs again", &none()).unwrap();
        assert_eq!(got.len(), 1);
        assert!(expand("just words, no @ mentions here", &none())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn sql_mention_attaches_the_statement_and_its_rows_as_one_chip() {
        let fake = Fake {
            sql: Some(robotou_core::SqlSnapshot {
                conn: "demo".to_string(),
                statement: "SELECT id FROM users;".to_string(),
                rows: 2,
                markdown: "| id |\n| --- |\n| 1 |\n| 2 |".to_string(),
            }),
            ..none()
        };
        let got = expand("count @sql", &fake).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "@sql demo · 2 rows");
        assert!(got[0]
            .1
            .starts_with("Connection: demo\n\nStatement:\n```sql\nSELECT id FROM users;\n```"));
        assert!(got[0].1.contains("| 2 |"), "{}", got[0].1);
        let err = expand("@sql", &none()).unwrap_err();
        assert!(err.contains("no SQL console"), "{err}");
    }

    #[test]
    fn read_limited_refuses_big_files() {
        let dir = std::env::temp_dir().join(format!("robotou-mention-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.txt");
        std::fs::write(&big, vec![b'x'; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let err = read_limited(&big, "big.txt").unwrap_err();
        assert!(err.contains("larger than 200 KB"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
