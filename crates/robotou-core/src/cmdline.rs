//! Parsing of command-line input such as `open "my file.rs"`.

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
    let words = split_words(line.trim().strip_prefix('/').unwrap_or(line.trim()));
    let mut iter = words.into_iter();
    let name = iter.next()?;
    Some((name, iter.collect()))
}

/// The text after the first `words` words, trimmed, exactly as typed: the argument of a raw
/// command whose name is that many words.
///
/// ```
/// let rest = robotou_core::cmdline::rest_after("sql filter name = 'x'", 2);
/// assert_eq!(rest, "name = 'x'");
/// ```
pub fn rest_after(line: &str, words: usize) -> &str {
    let mut rest = line.trim();
    rest = rest.strip_prefix('/').unwrap_or(rest);
    for _ in 0..words {
        rest = rest
            .split_once(char::is_whitespace)
            .map_or("", |(_, after)| after.trim_start());
    }
    rest.trim()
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

fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            None => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(current);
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
    fn empty_input_has_no_command() {
        assert!(parse_cmdline("").is_none());
        assert!(parse_cmdline("   ").is_none());
        assert!(parse_cmdline("/").is_none());
    }
}
