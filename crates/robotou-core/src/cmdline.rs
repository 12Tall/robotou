//! Parsing of command-line input such as `/open "my file.rs"`.

/// Splits a command-line string into a command name and its arguments.
///
/// A leading `/` is optional. Arguments are separated by whitespace; double or single quotes
/// group words containing spaces. Returns `None` when there is no command name.
///
/// ```
/// let (name, args) = robotou_core::cmdline::parse_cmdline("/open src/main.rs").unwrap();
/// assert_eq!(name, "open");
/// assert_eq!(args, vec!["src/main.rs"]);
/// ```
pub fn parse_cmdline(line: &str) -> Option<(String, Vec<String>)> {
    let words = split_words(line.trim().strip_prefix('/').unwrap_or(line.trim()));
    let mut iter = words.into_iter();
    let name = iter.next()?;
    Some((name, iter.collect()))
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
        let (name, args) = parse_cmdline("/open src/main.rs").unwrap();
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
    fn quotes_group_words() {
        let (name, args) = parse_cmdline(r#"/open "my notes/a b.txt""#).unwrap();
        assert_eq!(name, "open");
        assert_eq!(args, vec!["my notes/a b.txt"]);
        let (_, args) = parse_cmdline("/run 'echo hi' x").unwrap();
        assert_eq!(args, vec!["echo hi", "x"]);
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
