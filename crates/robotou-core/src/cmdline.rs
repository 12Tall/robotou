//! Parsing of command-line input such as `open "my file.rs"`.

use std::ops::Range;

/// One parsed word and the bytes it occupies in the source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub value: String,
    pub range: Range<usize>,
}

/// Splits a command-line string into a command name and its arguments.
///
/// A leading `/` is optional. Arguments are separated by whitespace; double or single quotes
/// group words containing spaces. Returns `None` when there is no command name.
///
/// ```
/// let (name, args) = robotou_core::cmdline::parse_cmdline("open src/main.rs").unwrap();
/// assert_eq!(name, "open");
/// assert_eq!(args, vec!["src/main.rs"]);
/// ```
pub fn parse_cmdline(line: &str) -> Option<(String, Vec<String>)> {
    let words = words(line);
    let mut iter = words.into_iter().map(|word| word.value);
    let name = iter.next()?;
    Some((name, iter.collect()))
}

/// Parses words while retaining their byte ranges. The same parser is used for execution and
/// for finding the argument currently being completed.
pub fn words(line: &str) -> Vec<Word> {
    let start = command_start(line);
    split_words(&line[start..], start)
}

/// Parses a fragment that contains arguments but no command name. A leading `/` is data here.
pub fn fragment_words(text: &str) -> Vec<Word> {
    split_words(text, 0)
}

/// Byte where the text after the first `count` words begins. Leading separators are included in
/// the prefix; trailing whitespace remains in the returned tail.
pub fn rest_start(line: &str, count: usize) -> usize {
    let parsed = words(line);
    let Some(word) = parsed.get(count.saturating_sub(1)) else {
        return line.len();
    };
    let mut at = word.range.end;
    while let Some(c) = line[at..].chars().next().filter(|c| c.is_whitespace()) {
        at += c.len_utf8();
    }
    at
}

/// The text after the first `words` words, trimmed, exactly as typed: the argument of a raw
/// command whose name is that many words.
///
/// ```
/// let rest = robotou_core::cmdline::rest_after("sql filter name = 'x'", 2);
/// assert_eq!(rest, "name = 'x'");
/// ```
pub fn rest_after(line: &str, count: usize) -> &str {
    line.get(rest_start(line, count)..).unwrap_or("").trim()
}

/// Quotes one command-line argument so parsing returns it unchanged.
pub fn quote_arg(value: &str) -> String {
    if !value
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '\'' | '"'))
    {
        return value.to_string();
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for c in value.chars() {
        if matches!(c, '\\' | '"') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

/// A typed path with `~/` (or a lone `~`) read as the home folder; other paths are kept as they
/// are.
pub fn expand_home(text: &str) -> std::path::PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match (text, home) {
        ("~", Some(home)) => home.into(),
        (_, Some(home)) if text.starts_with("~/") => {
            std::path::PathBuf::from(home).join(&text[2..])
        }
        _ => std::path::PathBuf::from(text),
    }
}

fn command_start(line: &str) -> usize {
    let mut at = 0;
    while let Some(c) = line[at..].chars().next().filter(|c| c.is_whitespace()) {
        at += c.len_utf8();
    }
    if line[at..].starts_with('/') {
        at += 1;
    }
    at
}

fn split_words(text: &str, offset: usize) -> Vec<Word> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut start = None;
    let mut quote: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match quote {
            Some('"') if c == '\\' => match chars.peek().copied() {
                Some((_, next @ ('\\' | '"'))) => {
                    chars.next();
                    current.push(next);
                }
                _ => current.push(c),
            },
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                start.get_or_insert(at);
                quote = Some(c);
            }
            None if c.is_whitespace() => {
                if let Some(from) = start.take() {
                    words.push(Word {
                        value: std::mem::take(&mut current),
                        range: offset + from..offset + at,
                    });
                }
            }
            None => {
                start.get_or_insert(at);
                current.push(c);
            }
        }
    }
    if let Some(from) = start {
        words.push(Word {
            value: current,
            range: offset + from..offset + text.len(),
        });
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_command_with_argument() {
        let (name, args) = parse_cmdline("open src/main.rs").unwrap();
        assert_eq!(name, "open");
        assert_eq!(args, vec!["src/main.rs"]);
    }

    #[test]
    fn slash_is_optional_and_spacing_is_flexible() {
        let (name, args) = parse_cmdline("  split   ").unwrap();
        assert_eq!(name, "split");
        assert!(args.is_empty());
        let (name, args) = parse_cmdline("run   cargo  test ").unwrap();
        assert_eq!(name, "run");
        assert_eq!(args, vec!["cargo", "test"]);
    }

    #[test]
    fn the_rest_of_the_line_is_kept_as_typed() {
        assert_eq!(rest_after("sql filter", 2), "");
        assert_eq!(rest_after("  /sql   filter   ", 2), "");
        assert_eq!(
            rest_after("sql filter  a = 'x  y' AND \"b\" > 1 ", 2),
            "a = 'x  y' AND \"b\" > 1"
        );
        assert_eq!(rest_after("/f\tx", 1), "x");
        assert_eq!(rest_after("filter x", 3), "");
    }

    #[test]
    fn word_ranges_preserve_compound_trailing_spaces() {
        let line = "files move data --into ";
        assert_eq!(&line[rest_start(line, 2)..], "data --into ");
        let line = "sql export csv ";
        assert_eq!(&line[rest_start(line, 2)..], "csv ");
    }

    #[test]
    fn quotes_group_words() {
        let (name, args) = parse_cmdline(r#"open "my notes/a b.txt""#).unwrap();
        assert_eq!(name, "open");
        assert_eq!(args, vec!["my notes/a b.txt"]);
        let (_, args) = parse_cmdline("term run 'echo hi' x").unwrap();
        assert_eq!(args, vec!["run", "echo hi", "x"]);
        let (_, args) = parse_cmdline(r#"/x "" y"#).unwrap();
        assert_eq!(args, vec!["", "y"]);
    }

    #[test]
    fn every_palette_path_round_trips_through_quoting() {
        let fixed = [
            "plain",
            "two words",
            "O'Brien.txt",
            "a\"b'c.txt",
            r"C:\\Users\\me\\a b.txt",
            "--leading-dash",
        ];
        for value in fixed
            .into_iter()
            .map(str::to_string)
            .chain((0..128).map(|n| {
                let pieces = ["a b", "'", "\"", "\\", "--", "中"];
                format!(
                    "{}{}{}",
                    pieces[n % pieces.len()],
                    n,
                    pieces[(n * 5 + 1) % pieces.len()]
                )
            }))
        {
            let line = format!("open {}", quote_arg(&value));
            let (_, args) = parse_cmdline(&line).unwrap();
            assert_eq!(args, [value], "{line}");
        }
    }

    #[test]
    fn empty_input_has_no_command() {
        assert!(parse_cmdline("").is_none());
        assert!(parse_cmdline("   ").is_none());
        assert!(parse_cmdline("/").is_none());
    }
}
