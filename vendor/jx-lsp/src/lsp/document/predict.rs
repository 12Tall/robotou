//! Offline prediction of the rest of a line. It reads only the open buffer:
//! earlier lines, names in scope and a few statement forms.
use super::completion::names_at;
use super::*;

// Work per key press stays bounded in large files.
const WINDOW: usize = 64 * 1024;
const LONGEST: usize = 160;

const FORMS: [&str; 6] = [
    "for i in 0..10 {",
    "while true {",
    "try {",
    "} catch (err) {",
    "} else {",
    "} else if ",
];

/// The last `WINDOW` bytes of `text`, starting at a character.
fn recent(text: &str) -> &str {
    let start = text.len().saturating_sub(WINDOW);
    (start..start + 4)
        .find_map(|i| text.get(i..))
        .unwrap_or(text)
}

fn identifier(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

/// The identifier that ends at the end of `text`.
pub(crate) fn word(text: &str) -> &str {
    let start = text.trim_end_matches(identifier).len();
    &text[start..]
}

/// Brackets left open by `text`, skipping quoted text. None when a bracket
/// closes one that `text` did not open.
fn brackets(text: &str) -> Vec<char> {
    let mut open = vec![];
    scan(text, &mut open);
    open
}

// Returns the byte offset of the first closer without an opener.
fn scan(text: &str, open: &mut Vec<char>) -> Option<usize> {
    let mut quote = None;
    let mut chars = text.char_indices();
    while let Some((i, ch)) = chars.next() {
        if let Some(q) = quote {
            if ch == '\\' {
                chars.next();
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' | '`' => quote = Some(ch),
            '(' => open.push(')'),
            '[' => open.push(']'),
            '{' => open.push('}'),
            ')' | ']' | '}' if open.pop() != Some(ch) => return Some(i),
            _ => {}
        }
    }
    None
}

fn code(line: &str) -> bool {
    !["//", "/*", "*"].iter().any(|s| line.starts_with(s))
}

/// Names sorted by their latest use before the cursor, then by length.
pub(crate) fn rank(names: &mut [String], before: &str) {
    let before = recent(before);
    let mut used = std::collections::HashMap::new();
    for (i, name) in before.split(|c| !identifier(c)).enumerate() {
        used.insert(name, i + 1);
    }
    names.sort_by_key(|name| {
        let last = used.get(name.as_str()).copied().unwrap_or(0);
        (std::cmp::Reverse(last), name.chars().count(), name.clone())
    });
}

/// Names that continue the word before `byte`, most likely first.
pub(crate) fn matching(
    source: &str,
    byte: usize,
    members: &dyn Fn(usize) -> Members,
) -> Vec<String> {
    let Some(before) = source.get(..byte) else {
        return vec![];
    };
    let prefix = word(before);
    let rest = &before[..before.len() - prefix.len()];
    // A number, a new name or an empty word outside a member access.
    if prefix.starts_with(|c: char| c.is_ascii_digit())
        || prefix.is_empty() && !rest.ends_with('.')
        || rest.ends_with("..")
        || declaration(word(rest.trim_end())).is_some()
    {
        return vec![];
    }
    let mut names = names_at(source, byte, members);
    names.retain(|name| name.starts_with(prefix));
    rank(&mut names, rest);
    names
}

/// Text to insert at `byte`, or None. The caller rules out strings and
/// comments. A prediction stays on the line and only appends to it.
pub(crate) fn predict(
    source: &str,
    byte: usize,
    members: &dyn Fn(usize) -> Members,
) -> Option<String> {
    let (before, after) = (source.get(..byte)?, source.get(byte..)?);
    if !after.lines().next().unwrap_or("").trim().is_empty() {
        return None;
    }
    let start = before.rfind(['\n', '\r']).map_or(0, |i| i + 1);
    let head = before[start..].trim_start();
    if head.is_empty() || head.len() > LONGEST {
        return None;
    }
    let earlier = &before[..start];
    let earlier = recent(earlier);
    let first = head.split(|c| !identifier(c)).next().unwrap_or("");
    // Repeating a declaration would define the same name twice.
    let repeats = declaration(first).is_none() && !matches!(first, "import" | "export");
    let letters = head.chars().count();

    if repeats && letters >= 3 {
        for line in earlier.lines().rev().map(str::trim) {
            if let Some(rest) = line.strip_prefix(head)
                && code(line)
                && !rest.is_empty()
                && line.len() <= LONGEST
            {
                return Some(rest.to_owned());
            }
        }
    }
    if letters >= 2 {
        for form in FORMS {
            if let Some(rest) = form.strip_prefix(head)
                && !rest.is_empty()
            {
                return Some(rest.to_owned());
            }
        }
    }
    // In a declaration, only the value can repeat an earlier expression.
    let from = if repeats {
        Some(0)
    } else {
        head.find('=').map(|i| i + 1)
    };
    if let Some(rest) = from.and_then(|from| repeat(head, from, earlier)) {
        return Some(rest);
    }

    let prefix = word(head);
    let names = matching(source, byte, members);
    // One letter is a guess unless the name is already in use.
    let seen = |name: &str| before.split(|c| !identifier(c)).any(|w| w == name);
    if let Some(name) = names.first()
        && !names.iter().any(|name| name == prefix)
        && (prefix.chars().count() >= 2
            || head[..head.len() - prefix.len()].ends_with('.')
            || seen(name))
    {
        return Some(name[prefix.len()..].to_owned());
    }

    // Close a finished argument list or index.
    if !head.ends_with(|c: char| identifier(c) || matches!(c, '\'' | '"' | '`' | ')' | ']')) {
        return None;
    }
    let close: String = brackets(head)
        .into_iter()
        .rev()
        .take_while(|&c| c != '}')
        .collect();
    (!close.is_empty()).then_some(close)
}

/// Continue the longest end of `head` that an earlier line also contains.
fn repeat(head: &str, from: usize, earlier: &str) -> Option<String> {
    let mut last = ' ';
    for (i, ch) in head.char_indices() {
        let inside = ch.is_whitespace() || identifier(last) && identifier(ch);
        last = ch;
        let tail = &head[i..];
        if inside || i < from {
            continue;
        }
        // Two tokens or more, one of them a name.
        if tail.chars().count() < 4 || !tail.contains(identifier) || tail.chars().all(identifier) {
            continue;
        }
        for (at, _) in earlier.rmatch_indices(tail) {
            let from = earlier[..at].rfind('\n').map_or(0, |i| i + 1);
            let lead = &earlier[from..at];
            if lead.contains("//")
                || !code(lead.trim_start())
                || tail.starts_with(identifier) && lead.ends_with(identifier)
            {
                continue;
            }
            let rest = earlier[at + tail.len()..].lines().next().unwrap_or("");
            let rest = &rest[..rest.find("//").unwrap_or(rest.len())];
            // Stop before a bracket that belongs to the earlier line.
            let mut open = brackets(head);
            let rest = &rest[..scan(rest, &mut open).unwrap_or(rest.len())];
            let rest = rest.trim_end();
            if !rest.is_empty() && rest.len() <= LONGEST {
                return Some(rest.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_end(source: &str) -> Option<String> {
        predict(source, source.len(), &|_| {
            ["get", "add"].map(|n| (n.into(), 2, String::new())).into()
        })
    }

    #[test]
    fn repeats_lines_and_expressions() {
        assert_eq!(at_end("print(\"a\")\npri").unwrap(), "nt(\"a\")");
        assert_eq!(
            at_end("print(add(20, 22))\nconst x = add(").unwrap(),
            "20, 22)"
        );
        assert_eq!(at_end("// print(9)\nprint(").as_deref(), None);
        // A declaration is not repeated.
        assert_eq!(at_end("const total = 1\nconst to"), None);
    }

    #[test]
    fn predicts_names_forms_and_closers() {
        assert_eq!(at_end("for").unwrap(), " i in 0..10 {");
        assert_eq!(at_end("}\n  } ca").unwrap(), "tch (err) {");
        assert_eq!(at_end("const total = 1\nconst x = t").unwrap(), "otal");
        assert_eq!(at_end("const c = 1\nc.g").unwrap(), "et");
        assert_eq!(at_end("print(f([1, 2").unwrap(), "]))");
        assert_eq!(at_end("const 数量 = 1\nprint(数").unwrap(), "量");
        assert_eq!(at_end("let q = 1; z = q"), None);
        assert_eq!(at_end(""), None);
        // Text after the cursor belongs to the user.
        assert_eq!(predict("pri x", 3, &|_| vec![]), None);
        assert_eq!(predict("pri \nx", 3, &|_| vec![]).unwrap(), "nt");
    }

    #[test]
    fn ranks_by_latest_use() {
        let source = "const total = 1\nconst totem = 2\nprint(total)\nto";
        assert_eq!(
            matching(source, source.len(), &|_| vec![]),
            ["total", "totem"]
        );
    }
}
