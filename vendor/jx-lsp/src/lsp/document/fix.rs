//! Quick fixes for the names that nothing declares.
use super::*;
use crate::suggest::{self, Suggestion};
use crate::vm::Mistake;

/// The warnings of a file, sorted by position.
pub(crate) fn warnings(source: &str, found: &[Mistake]) -> String {
    let mut cursor = Cursor::new(source);
    let items: Vec<_> = found
        .iter()
        .map(|m| warning(&mut cursor, source, m))
        .collect();
    items.join(",")
}

/// One warning. The cursor moves to its start.
fn warning(cursor: &mut Cursor, source: &str, found: &Mistake) -> String {
    let error = &found.error.error;
    cursor.advance(error.pos);
    let name = word(&source[cursor.byte..]);
    let width = name.encode_utf16().count().max(1);
    let range = cursor.range(error.pos, width);
    report(&range, 2, &error.message, &quote(&error.message))
}

fn word(text: &str) -> &str {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    &text[..text.find(|c| !part(c)).unwrap_or(text.len())]
}

/// The code actions for `wanted`, a byte range that can be empty.
pub(crate) fn fixes(
    uri: &str,
    source: &str,
    found: &[Mistake],
    wanted: std::ops::Range<usize>,
) -> String {
    let mut cursor = Cursor::new(source);
    let mut actions = vec![];
    for mistake in found {
        let Some(name) = &mistake.name else {
            continue;
        };
        cursor.advance(mistake.error.error.pos);
        let start = cursor.byte;
        if start > wanted.end {
            break;
        }
        if start + name.len() < wanted.start || word(&source[start..]) != name {
            continue;
        }
        let warning = warning(&mut cursor, source, mistake);
        let range = cursor.range(mistake.error.error.pos, name.encode_utf16().count());
        let scope = crate::lsp::assist::in_scope(source, start);
        let fixes: Vec<_> = suggest::names(name, scope)
            .into_iter()
            .filter_map(|s| fix(source, &range, &s))
            .collect();
        let preferred = fixes.len() == 1;
        for (title, edits) in fixes {
            actions.push(format!(
                r#"{{"title":{},"kind":"quickfix","diagnostics":[{warning}],"isPreferred":{preferred},"edit":{{"changes":{{{}:[{edits}]}}}}}}"#,
                quote(&title),
                quote(uri)
            ));
        }
    }
    format!("[{}]", actions.join(","))
}

/// The title and the edits. An import comes first, since it can be at the
/// same place as the name.
fn fix(source: &str, range: &str, suggestion: &Suggestion) -> Option<(String, String)> {
    let name = &suggestion.name;
    let rename = format!(r#"{{"range":{range},"newText":{}}}"#, quote(name));
    let Some(path) = suggestion.from else {
        return Some((format!("Change to '{name}'"), rename));
    };
    let import = completion::import_edit(source, path, name)?;
    Some(if suggestion.exact {
        (format!("Import '{name}' from \"{path}\""), import)
    } else {
        (
            format!("Change to '{name}' and import it from \"{path}\""),
            format!("{import},{rename}"),
        )
    })
}
