use super::*;
use crate::stdlib::help::{self, Entry};
use std::collections::BTreeMap;
use std::fmt::Write;

/// The LSP kind of a name, its signature and a description, if any.
type Item = (u8, String, &'static str);

fn standard(path: &str, entry: &Entry, kind: u8) -> Item {
    (kind, entry.usage(path), entry.text)
}

#[derive(Default)]
struct Items(BTreeMap<String, Item>);

impl Items {
    fn add(&mut self, name: &str, kind: u8) {
        self.0.insert(name.to_owned(), (kind, String::new(), ""));
    }

    fn list(self) -> String {
        let items: Vec<_> = self
            .0
            .into_iter()
            .map(|(name, (kind, detail, text))| {
                let mut help = String::new();
                for (key, value) in [("detail", detail.as_str()), ("documentation", text)] {
                    if !value.is_empty() {
                        help.push_str(&format!(r#","{key}":{}"#, quote(value)));
                    }
                }
                format!(r#"{{"label":{},"kind":{kind}{help}}}"#, quote(&name))
            })
            .collect();
        format!("[{}]", items.join(","))
    }

    fn standard(&mut self, module: &str) {
        for &(path, entries) in help::MODULES.iter().filter(|m| m.0 == module) {
            for entry in entries {
                // Classes start with a capital letter.
                let class = entry.name.starts_with(char::is_uppercase);
                let kind = if class { 7 } else { 3 };
                self.0
                    .insert(entry.name.to_owned(), standard(path, entry, kind));
            }
        }
    }
}

// Import lists are useful precisely when they are incomplete, before the
// parser can build a program. Use the compiler's registry for actual exports.
fn imports(
    tokens: &[Token],
    pos: Pos,
    names: &mut Items,
    context: Option<workspace::Context>,
) -> Option<Items> {
    let mut i = 0;
    while i + 1 < tokens.len() {
        if spelling(&tokens[i]) != "import" || spelling(&tokens[i + 1]) != "{" {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut bound = vec![];
        i += 2;
        while i < tokens.len() && spelling(&tokens[i]) != "}" {
            if let Kind::Word(name) = &tokens[i].kind
                && name != "as"
                && tokens.get(i + 1).map(spelling) != Some("as")
            {
                names.add(name, 6);
                let original = match spelling(&tokens[i - 1]) {
                    "as" => spelling(&tokens[i - 2]),
                    _ => name,
                };
                bound.push((name, original));
            }
            i += 1;
        }
        // Describe imported functions by their original names.
        if let [from, module, ..] = tokens.get(i + 1..).unwrap_or(&[])
            && spelling(from) == "from"
            && let Kind::Text(module) = &module.kind
            && let Some((path, _)) = help::MODULES.iter().find(|m| m.0 == module)
        {
            for (name, original) in bound {
                if let Some(entry) = help::find(path, original) {
                    names.0.insert(name.clone(), standard(path, entry, 6));
                }
            }
        }
        if let Some(close) = tokens.get(i)
            && pos >= end(&tokens[start])
            && pos <= close.pos
            && tokens.get(i + 1).map(spelling) == Some("from")
            && let Some(Token {
                kind: Kind::Text(module),
                ..
            }) = tokens.get(i + 2)
        {
            let mut exports = Items::default();
            if module.starts_with("std.") {
                exports.standard(module);
                return Some(exports);
            }
            if let Some(context) = context
                && let Some(source) = context.source(module)
            {
                for (name, kind) in workspace::exports(&source) {
                    exports.add(&name, kind);
                }
                return Some(exports);
            }
        }
    }
    None
}

/// The completion list. `quoted` tells that typing a quote asked for it.
pub(crate) fn complete(
    server: &crate::lsp::Server,
    doc: &crate::lsp::Document,
    line: usize,
    character: usize,
    quoted: bool,
    members: &dyn Fn(usize) -> Members,
) -> Option<String> {
    let source = doc.source.as_ref();
    let context = workspace::Context::new(server, doc);
    let mut cursor = Cursor::new(source);
    let pos = cursor.locate(line, character)?;
    if let Some(path) = module_path(source, cursor.byte) {
        // Replace the whole path: editors take the dot as the end of a word.
        let units = |text: &str| text.encode_utf16().count();
        let start = character - units(&source[path.start..cursor.byte]);
        let end = character + units(&source[cursor.byte..path.end]);
        let local = context
            .map(|ctx| ctx.paths(&source[path.start..cursor.byte]))
            .unwrap_or_default();
        let items: Vec<_> = help::MODULES
            .iter()
            .filter(|_| !source[path.clone()].starts_with('.'))
            .map(|(name, _)| *name)
            .chain(local.iter().map(String::as_str))
            .map(|name| {
                let name = quote(name);
                format!(
                    r#"{{"label":{name},"kind":9,"textEdit":{{"range":{{"start":{{"line":{line},"character":{start}}},"end":{{"line":{line},"character":{end}}}}},"newText":{name}}}}}"#
                )
            })
            .collect();
        return Some(format!("[{}]", items.join(",")));
    }
    if quoted {
        return Some("[]".into());
    }
    let mut unimported = String::new();
    let items = candidates(source, pos, members, Some(&mut unimported), context);
    let mut list = items.list();
    if !unimported.is_empty() {
        list.pop();
        // Each item starts with a comma.
        let first = usize::from(list == "[");
        list.push_str(&unimported[first..]);
        list.push(']');
    }
    Some(list)
}

/// Where a file imports from the library, and how to add a name there.
struct Importer<'a> {
    source: &'a str,
    tokens: &'a [Token],
    taken: std::collections::HashSet<&'a str>,
    // Each `import { a } from "path"`: its first token, the closing brace and
    // the path.
    imports: Vec<(usize, usize, &'a str)>,
    top: String,
    newline: &'static str,
}

/// The end of an import list, and the text around a name added to it.
type List = (String, &'static str, &'static str);

impl<'a> Importer<'a> {
    /// `tokens` are those of `source` without comments.
    fn new(source: &'a str, tokens: &'a [Token]) -> Self {
        let mut taken = std::collections::HashSet::new();
        // Names that a top-level import could clash with, but that are not
        // candidates: `const { a, b } = f()` and `const value, err = f()`.
        let mut i = 0;
        while i < tokens.len() {
            if matches!(spelling(&tokens[i]), "const" | "let") {
                for token in &tokens[i + 1..] {
                    match &token.kind {
                        Kind::Word(name) => {
                            taken.insert(name.as_str());
                        }
                        Kind::Symbol("{" | "}" | "[" | "]" | "," | ":" | "...") => {}
                        _ => break,
                    }
                }
            }
            i += 1;
        }
        let mut imports = vec![];
        for (i, token) in tokens.iter().enumerate() {
            if spelling(token) == "import"
                && tokens.get(i + 1).map(spelling) == Some("{")
                && let Some(close) = (i + 2..tokens.len()).find(|&k| spelling(&tokens[k]) == "}")
                && let Some([from, path]) = tokens.get(close + 1..close + 3)
                && spelling(from) == "from"
                && let Kind::Text(path) = &path.kind
            {
                imports.push((i, close, path.as_str()));
            }
        }
        // A new line goes before the first import, or at the top of the file:
        // comments stay with the code that they describe.
        let top = imports
            .first()
            .map_or(Pos { line: 1, col: 1 }, |import| tokens[import.0].pos);
        Self {
            source,
            tokens,
            taken,
            imports,
            top: at(source, top),
            newline: if source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            },
        }
    }

    fn list(&self, path: &str) -> Option<List> {
        let import = self.imports.iter().find(|import| import.2 == path)?;
        let last = &self.tokens[import.1 - 1];
        let (before, after) = match spelling(last) {
            "{" if last.end_col == self.tokens[import.1].pos.col => (" ", " "),
            "{" | "," => (" ", ""),
            _ => (", ", ""),
        };
        Some((at(self.source, end(last)), before, after))
    }

    /// The edit that adds `name` to the list, or `import` as a new line.
    fn edit(&self, list: &Option<List>, name: &str, import: &str) -> String {
        let (place, text) = match list {
            Some((place, before, after)) => (place, format!("{before}{name}{after}")),
            None => (&self.top, format!("{import}{}", self.newline)),
        };
        format!(
            r#"{{"range":{{"start":{place},"end":{place}}},"newText":{}}}"#,
            quote(&text)
        )
    }
}

fn at(source: &str, pos: Pos) -> String {
    let mut cursor = Cursor::new(source);
    cursor.advance(pos);
    cursor.position(0)
}

/// The edit that imports a library function, unless its name is in use.
pub(super) fn import_edit(source: &str, path: &str, name: &str) -> Option<String> {
    let mut tokens = editor_tokens(source);
    tokens.retain(|token| !is_comment(token));
    let importer = Importer::new(source, &tokens);
    let entry = help::find(path, name).filter(|_| !importer.taken.contains(name))?;
    Some(importer.edit(&importer.list(path), name, &entry.import(path)))
}

/// Library functions that are not imported yet. Choosing one also adds its
/// import. Only editors can do that, so the REPL does not list them.
///
/// `typed` is the start of the word at the cursor. Keep the names with a part
/// that starts with the same letter, such as `text` for readText: the editor
/// filters them again, and the full list is slow to send on every key.
fn unimported(source: &str, tokens: &[Token], visible: &Items, typed: &str, out: &mut String) {
    let first = typed.chars().next().map(|c| c.to_ascii_lowercase());
    let matches = |name: &str| {
        first.is_none_or(|first| {
            name.char_indices()
                .any(|(i, c)| c.to_ascii_lowercase() == first && (i == 0 || !c.is_lowercase()))
        })
    };
    let importer = Importer::new(source, tokens);
    for &(path, entries) in help::MODULES {
        let list = importer.list(path);
        for entry in entries {
            let name = entry.name;
            if !matches(name) || visible.0.contains_key(name) || importer.taken.contains(name) {
                continue;
            }
            let import = entry.import(path);
            let edit = importer.edit(&list, name, &import);
            let class = name.starts_with(char::is_uppercase);
            let kind = if class { 7 } else { 3 };
            let label = quote(name);
            write!(
                out,
                r#",{{"label":{label},"kind":{kind},"sortText":"~{name}","labelDetails":{{"description":"{path}"}},"detail":{},"documentation":{},"additionalTextEdits":[{edit}]}}"#,
                quote(&entry.usage(path)),
                quote(&format!("{}\n\n{import}", entry.text))
            )
            .unwrap();
        }
    }
}

/// Completion candidates at `pos`, shared by jx-lsp and the REPL. `members`
/// receives the token index of the receiver before a '.'. Items that add an
/// import go to `library`.
fn candidates(
    source: &str,
    pos: Pos,
    members: &dyn Fn(usize) -> Members,
    library: Option<&mut String>,
    context: Option<workspace::Context>,
) -> Items {
    let mut tokens = editor_tokens(source);
    for token in &tokens {
        let line = spelling(token) == "//" && pos == end(token);
        if token.pos < pos
            && (pos < end(token) || line)
            && (is_comment(token) || matches!(token.kind, Kind::Text(_) | Kind::Template { .. }))
        {
            return Items::default();
        }
    }
    tokens.retain(|token| !is_comment(token));
    let mut before = tokens.partition_point(|t| t.pos < pos);
    if before > 0
        && matches!(tokens[before - 1].kind, Kind::Word(_))
        && pos <= end(&tokens[before - 1])
    {
        before -= 1;
    }
    let mut items = Items::default();
    if before > 0 && matches!(spelling(&tokens[before - 1]), "." | "?.") {
        if before > 1 && spelling(&tokens[before - 2]) == "JSON" {
            items.standard("std.json");
        } else if before > 1 {
            for (name, kind, detail) in members(before - 2) {
                items.0.insert(name, (kind, detail, ""));
            }
        }
        return items;
    }
    if let Some(exports) = imports(&tokens, pos, &mut items, context) {
        return exports;
    }
    for word in KEYWORDS.split_whitespace() {
        items.add(word, 14);
    }
    for name in TYPES.split_whitespace() {
        items.add(name, 25);
    }
    items.add("JSON", 9);

    // Keep declarations from enclosing braces only. At file scope include
    // later declarations too, for forward references to functions and types.
    let mut scopes = vec![items];
    let mut params = Items::default();
    let mut in_params = false;
    for (i, token) in tokens.iter().enumerate() {
        if token.pos >= pos {
            break;
        }
        let word = spelling(token);
        match word {
            "(" if i >= 2
                && spelling(&tokens[i - 1]) == "catch"
                && spelling(&tokens[i - 2]) == "}" =>
            {
                in_params = true
            }
            "(" if i >= 2 && matches!(spelling(&tokens[i - 2]), "fn" | "function") => {
                in_params = true
            }
            ")" => in_params = false,
            "{" => scopes.push(std::mem::take(&mut params)),
            "}" if scopes.len() > 1 => {
                scopes.pop();
            }
            "=>" => params = Items::default(),
            _ => {}
        }
        if let Kind::Word(name) = &token.kind
            && i > 0
        {
            let prev = spelling(&tokens[i - 1]);
            if in_params && matches!(prev, "(" | "," | "...") {
                params.add(name, 6);
            } else if let Some((_, kind)) = declaration(prev) {
                scopes.last_mut().unwrap().add(name, kind);
            }
        }
    }
    let mut result = Items::default();
    let mut depth = 0usize;
    for pair in tokens.windows(2) {
        match spelling(&pair[0]) {
            "{" => depth += 1,
            "}" => depth = depth.saturating_sub(1),
            word if depth == 0 && pair[1].pos >= pos => {
                if let Some((_, kind)) = declaration(word)
                    && let Kind::Word(name) = &pair[1].kind
                {
                    result.add(name, kind);
                }
            }
            _ => {}
        }
    }
    for scope in scopes {
        result.0.extend(scope.0);
    }
    // Not where a new name is being declared, or just after a literal.
    let last = before.checked_sub(1).map(|i| &tokens[i]);
    if let Some(out) = library
        && last.is_none_or(|t| {
            let literal = matches!(t.kind, Kind::Text(_) | Kind::Number(_));
            declaration(spelling(t)).is_none() && !(literal && t.end_line == pos.line)
        })
    {
        let typed = tokens
            .get(before)
            .filter(|t| t.pos < pos)
            .map_or("", |t| spelling(t));
        unimported(source, &tokens, &result, typed, out);
    }
    result
}

/// Candidate names at a byte offset, sorted, for the REPL.
pub(crate) fn names_at(
    source: &str,
    byte: usize,
    members: &dyn Fn(usize) -> Members,
) -> Vec<String> {
    let mut cursor = Cursor::new(source);
    while cursor.byte < byte && cursor.step() {}
    candidates(source, cursor.pos, members, None, None)
        .0
        .into_keys()
        .collect()
}

/// The byte range of the module path being written at `byte`, as in
/// `import { x } from "std.`. The closing quote may be missing.
pub(crate) fn module_path(source: &str, byte: usize) -> Option<std::ops::Range<usize>> {
    let before = source.get(..byte)?;
    // Most positions need no second look at the whole file.
    let line = before.rsplit('\n').next().unwrap_or("");
    line.contains("from").then_some(())?;
    let mut cursor = Cursor::new(source);
    while cursor.byte < byte && cursor.step() {}
    let mut tokens = editor_tokens(source);
    tokens.retain(|t| !is_comment(t) && t.pos < cursor.pos);
    if let Some(last) = tokens.last()
        && matches!(last.kind, Kind::Text(_))
        && cursor.pos < end(last)
    {
        tokens.pop();
    }
    let [.., close, from] = tokens.as_slice() else {
        return None;
    };
    if (spelling(close), spelling(from)) != ("}", "from") {
        return None;
    }
    let mut cursor = Cursor::new(source);
    cursor.advance(end(from));
    let text = before.get(cursor.byte..)?.trim_start();
    let quote = text.chars().next().filter(|q| matches!(q, '"' | '\''))?;
    let path = &text[1..];
    if path.contains(|c: char| c == quote || c.is_whitespace()) {
        return None;
    }
    let rest = &source[byte..];
    let after = rest
        .find(|c: char| c == quote || c == ';' || c.is_whitespace())
        .unwrap_or(rest.len());
    Some(byte - path.len()..byte + after)
}
