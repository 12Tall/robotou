//! Finds the `http(s)://` URL under a cursor in a line of text (Ctrl+click and Ctrl+Enter in the
//! editor and the terminal).

/// Characters that end a URL when they come straight after it.
const TRAILING: &[char] = &['.', ',', ';', ':', '\'', '"', ')', ']', '}', '>'];

/// The `http://` or `https://` URL that covers character `col` (0-based, counted in chars) of
/// `line`. Trailing punctuation is not part of the URL, but a closing bracket is when the URL
/// opens one (`https://x.org/a_(b)`). `None` when no URL covers the column.
pub fn find_url_at(line: &str, col: usize) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut start = 0;
    while start < chars.len() {
        if !starts_url(&chars, start) {
            start += 1;
            continue;
        }
        let end = token_end(&chars, start);
        let end = trim_url(&chars[start..end]) + start;
        if col >= start && col < end {
            return Some(chars[start..end].iter().collect());
        }
        start = end.max(start + 1);
    }
    None
}

/// True when `http://` or `https://` begins at `at`, not inside a longer word.
fn starts_url(chars: &[char], at: usize) -> bool {
    if at > 0 && chars[at - 1].is_alphanumeric() {
        return false;
    }
    let rest: String = chars[at..]
        .iter()
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    let scheme_len = if rest.starts_with("https://") {
        8
    } else if rest.starts_with("http://") {
        7
    } else {
        return false;
    };
    chars
        .get(at + scheme_len)
        .is_some_and(|c| !c.is_whitespace() && !TRAILING.contains(c))
}

/// Index just after the last character of the token that starts at `start`: a token runs to
/// whitespace or to one of `<>"` and the backtick.
fn token_end(chars: &[char], start: usize) -> usize {
    chars[start..]
        .iter()
        .position(|c| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`'))
        .map_or(chars.len(), |n| start + n)
}

/// The length of `url` without its trailing punctuation. A closing bracket stays when the
/// bracket opens inside the URL too.
fn trim_url(url: &[char]) -> usize {
    let mut len = url.len();
    while len > 0 {
        let last = url[len - 1];
        if !TRAILING.contains(&last) {
            break;
        }
        if matches!(last, ')' | ']' | '}') {
            let (open, close) = match last {
                ')' => ('(', ')'),
                ']' => ('[', ']'),
                _ => ('{', '}'),
            };
            let opened = url[..len].iter().filter(|c| **c == open).count();
            let closed = url[..len].iter().filter(|c| **c == close).count();
            if closed <= opened {
                break;
            }
        }
        len -= 1;
    }
    len
}

/// Only explicit web URLs can leave the reader. Never hand arbitrary schemes,
/// local paths or credentials from a document to an OS protocol handler.
pub fn web_url(href: &str) -> Option<url::Url> {
    let href = href.trim();
    if href.len() > 8192 || href.chars().any(char::is_control) {
        return None;
    }
    let (scheme, _) = href.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let url = url::Url::parse(href).ok()?;
    (url.has_host() && url.username().is_empty() && url.password().is_none()).then_some(url)
}

/// Opens `url` in the system's browser; false when there is no way to.
pub fn open_in_system_browser(url: &str) -> bool {
    let Some(url) = web_url(url) else {
        return false;
    };
    let url = url.as_str();
    use std::process::{Command, Stdio};
    let mut command = if cfg!(target_os = "windows") {
        let mut c = Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else {
        let mut c = Command::new(if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        });
        c.arg(url);
        c
    };
    let Ok(mut child) = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    true
}

/// Byte ranges for styling and hit testing text URLs before line wrapping.
pub fn web_ranges(line: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    static URL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    URL.get_or_init(|| regex::Regex::new(r#"(?i)https?://[^\s<>"`]+"#).unwrap())
        .find_iter(line)
        .filter_map(|m| {
            let text = m
                .as_str()
                .trim_end_matches(['。', '，', '！', '？', '；', '）', '】', '》', '”']);
            let chars: Vec<_> = text.chars().collect();
            let length: usize = chars[..trim_url(&chars)].iter().map(|c| c.len_utf8()).sum();
            web_url(&text[..length]).map(|_| m.start()..m.start() + length)
        })
}

/// Raster formats shared by terminal path recognition and the desktop preview.
pub fn preview_image_mime(path: &std::path::Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// A file named in program output, with the line and column after it when given (1-based, as
/// compilers print them): `src/main.rs:12:5`, `app.ts(12,5)`, `"/x/y.py"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub path: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

/// The file place that covers character `col` of `line`, if any. A word counts as a path when
/// it has a line number, or a `/` (or `\`) and a name with a dot: `e.g.` and `1.5` do not.
/// URLs are not places.
pub fn find_place_at(line: &str, col: usize) -> Option<Place> {
    let chars: Vec<char> = line.chars().collect();
    if col >= chars.len() {
        return None;
    }
    let ends = |c: &char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>');
    if ends(&chars[col]) {
        return None;
    }
    let start = chars[..col].iter().rposition(ends).map_or(0, |i| i + 1);
    let end = chars[col..]
        .iter()
        .position(ends)
        .map_or(chars.len(), |n| col + n);
    let mut word: String = chars[start..end].iter().collect();
    if word.contains("://") {
        return None;
    }
    // Brackets around it, and punctuation after it.
    word = word.trim_start_matches(['(', '[', '{']).to_string();
    while word.ends_with(['.', ',', ';', ':', ']', '}']) {
        word.pop();
    }
    let number = |s: &str| s.parse::<u32>().ok().filter(|n| *n > 0);
    let (path, line, col) = if let Some(open) = word.rfind('(').filter(|_| word.ends_with(')')) {
        // `file(12,5)` (TypeScript, MSBuild).
        let inside = &word[open + 1..word.len() - 1];
        let mut parts = inside.split(',').map(str::trim);
        let line = parts.next().and_then(number)?;
        (
            word[..open].to_string(),
            Some(line),
            parts.next().and_then(number),
        )
    } else {
        word = word.trim_end_matches(')').to_string();
        // `file:12:5` or `file:12`; a drive letter's colon (`C:\x`) is not a line.
        let mut parts: Vec<&str> = word.rsplitn(3, ':').collect();
        parts.reverse();
        match parts.as_slice() {
            [path, l, c] if number(l).is_some() && number(c).is_some() => {
                (path.to_string(), number(l), number(c))
            }
            [rest @ .., l] if number(l).is_some() && !rest.is_empty() => {
                (rest.join(":"), number(l), None)
            }
            _ => (word.clone(), None, None),
        }
    };
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let slash = path.contains(['/', '\\']);
    let looks_like_file = name.contains('.') && name.chars().any(char::is_alphabetic);
    if path.is_empty() || name.is_empty() || !(line.is_some() || (slash && looks_like_file)) {
        return None;
    }
    if line.is_some() && !name.chars().any(char::is_alphabetic) {
        // `12:30:45` is a time, not a file.
        return None;
    }
    Some(Place { path, line, col })
}

/// Formats supported by the built-in terminal image decoder.
pub fn terminal_image(path: &std::path::Path) -> bool {
    matches!(
        preview_image_mime(path),
        Some("image/jpeg" | "image/png" | "image/gif")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_url_under_the_column() {
        let line = "see https://example.org/docs now";
        assert_eq!(
            find_url_at(line, 4).as_deref(),
            Some("https://example.org/docs")
        );
        assert_eq!(
            find_url_at(line, 10).as_deref(),
            Some("https://example.org/docs")
        );
        assert_eq!(find_url_at(line, 3), None, "before the URL");
        assert_eq!(find_url_at(line, 28), None, "after the URL");
    }

    #[test]
    fn a_url_at_the_end_of_the_line_is_found() {
        let line = "open http://localhost:8080/x";
        assert_eq!(
            find_url_at(line, 26).as_deref(),
            Some("http://localhost:8080/x")
        );
        assert_eq!(find_url_at(line, 28), None, "past the end");
    }

    #[test]
    fn trailing_punctuation_is_not_part_of_the_url() {
        assert_eq!(
            find_url_at("Read https://a.org/b.", 8).as_deref(),
            Some("https://a.org/b")
        );
        assert_eq!(
            find_url_at("see https://a.org/x?, or", 6).as_deref(),
            Some("https://a.org/x?")
        );
        assert_eq!(
            find_url_at("(https://a.org/y).", 3).as_deref(),
            Some("https://a.org/y")
        );
        assert_eq!(
            find_url_at("\"https://a.org/z\";", 9).as_deref(),
            Some("https://a.org/z")
        );
        assert_eq!(
            find_url_at("https://a.org/q...", 0).as_deref(),
            Some("https://a.org/q")
        );
    }

    #[test]
    fn balanced_closing_brackets_stay_in_the_url() {
        assert_eq!(
            find_url_at("see https://en.wikipedia.org/wiki/Rust_(film)", 10).as_deref(),
            Some("https://en.wikipedia.org/wiki/Rust_(film)")
        );
        assert_eq!(
            find_url_at("(see https://en.wikipedia.org/wiki/Rust_(film))", 10).as_deref(),
            Some("https://en.wikipedia.org/wiki/Rust_(film)")
        );
        assert_eq!(
            find_url_at("[https://a.org/a]", 1).as_deref(),
            Some("https://a.org/a")
        );
    }

    #[test]
    fn lines_without_a_url_give_none() {
        assert_eq!(find_url_at("fn main() {}", 3), None);
        assert_eq!(find_url_at("", 0), None);
        assert_eq!(find_url_at("ftp://example.org", 2), None);
        assert_eq!(find_url_at("https://", 0), None, "a bare scheme is no URL");
        assert_eq!(find_url_at("xhttps://a.org", 2), None, "inside a word");
    }

    #[test]
    fn two_urls_on_one_line_are_told_apart() {
        let line = "https://a.org and https://b.org";
        assert_eq!(find_url_at(line, 2).as_deref(), Some("https://a.org"));
        assert_eq!(find_url_at(line, 25).as_deref(), Some("https://b.org"));
        assert_eq!(find_url_at(line, 16), None, "between them");
    }

    #[test]
    fn columns_count_chars_not_bytes() {
        let line = "héllo https://a.org";
        assert_eq!(find_url_at(line, 8).as_deref(), Some("https://a.org"));
    }

    #[test]
    fn places_in_compiler_output_are_found_with_their_line_and_column() {
        let at = |line: &str, word: &str| {
            let col = line.find(word).unwrap() + 1;
            find_place_at(line, col)
        };
        let place = |path: &str, line: Option<u32>, col: Option<u32>| {
            Some(Place {
                path: path.to_string(),
                line,
                col,
            })
        };
        let rust = "  --> src/main.rs:12:5";
        assert_eq!(at(rust, "src"), place("src/main.rs", Some(12), Some(5)));
        assert_eq!(at(rust, ":12"), place("src/main.rs", Some(12), Some(5)));
        assert_eq!(
            at("app.ts(3,14): error TS2304", "app"),
            place("app.ts", Some(3), Some(14))
        );
        assert_eq!(
            at("  File \"/x/y.py\", line 4", "/x"),
            place("/x/y.py", None, None)
        );
        assert_eq!(
            at("see Makefile:7.", "Make"),
            place("Makefile", Some(7), None)
        );
        assert_eq!(
            at("C:\\src\\a.rs:3:1 here", "src"),
            place("C:\\src\\a.rs", Some(3), Some(1))
        );
        assert_eq!(at("(lib/util.go)", "lib"), place("lib/util.go", None, None));
        // Not places.
        for (line, word) in [
            ("e.g. this", "e.g"),
            ("at 12:30:45", "12"),
            ("version 1.5", "1.5"),
            ("open https://x.org/a.rs:3", "x.org"),
            ("plain words", "plain"),
            ("a dir src/", "src"),
        ] {
            assert_eq!(at(line, word), None, "{line}");
        }
    }
}

#[cfg(test)]
mod web_tests {
    use super::*;

    #[test]
    fn documents_can_launch_only_web_links() {
        for href in [
            "javascript:alert(1)",
            "data:text/html,x",
            "file:///tmp/mail",
            "/tmp/file",
            "//host/path",
            "https://user@host/path",
            "https://example.org/\npath",
        ] {
            assert!(web_url(href).is_none(), "{href}");
        }
        let line = "(https://a.test/a_(b)). See HTTP://b.test/very-long?abc=12&lang=zh。";
        assert_eq!(
            web_ranges(line)
                .map(|range| &line[range])
                .collect::<Vec<_>>(),
            [
                "https://a.test/a_(b)",
                "HTTP://b.test/very-long?abc=12&lang=zh"
            ]
        );
    }
}
