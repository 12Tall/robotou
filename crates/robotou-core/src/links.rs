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
}
