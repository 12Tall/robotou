//! Protocol translation: builds the JSON of each request from an editor call, and turns server
//! answers into [`LspReply`] values with the editor's char positions. Everything here is pure, so
//! it can be tested with canned JSON.

use std::borrow::Cow;
use std::path::Path;

use lsp_types::{
    AnnotatedTextEdit, CodeActionOrCommand, CompletionItem as LspCompletionItem,
    CompletionItemKind, CompletionResponse, Diagnostic as LspDiagnostic, DiagnosticSeverity,
    DocumentChangeOperation, DocumentChanges, DocumentSymbol, DocumentSymbolResponse,
    Documentation, GotoDefinitionResponse, Hover, HoverContents, Location as LspLocation,
    NumberOrString, OneOf, ParameterLabel, PublishDiagnosticsParams, SignatureHelp, SymbolKind,
    TextEdit, Uri, WorkspaceEdit as LspWorkspaceEdit,
};
use robotou_core::{
    CodeActionC, CompletionItem, Diagnostic, FileEdits, Location, LocationKind, LspCall,
    LspCallKind, LspPos, LspRange, LspReply, Severity, SignatureInfo, SignatureParam, SymbolC,
    TextEditC,
};
use serde_json::{json, Value};

use crate::convert::{
    char_pos_to_wire, line_text, marked_string_to_plain, markup_to_plain, path_to_uri, uri_to_path,
    wire_range_to_char, Encoding,
};

/// Reads the text of a document: the open copy when the manager has one, else the file on disk.
pub type TextOf<'a> = dyn Fn(&Path) -> Option<Cow<'a, str>> + 'a;

/// The `initialize` parameters: root folder, and the client capabilities for everything the
/// editor uses. `process_id` is robotou's process when the server runs on this machine; a
/// server on a host gets none, as robotou's id means nothing there, and servers that watch
/// their client's process (those built on `vscode-languageserver`) would end within seconds.
pub fn initialize_params(root: &Path, process_id: Option<u32>) -> Value {
    let uri = path_to_uri(root).map_or(Value::Null, Value::String);
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    json!({
        "processId": process_id,
        "clientInfo": {"name": "robotou", "version": env!("CARGO_PKG_VERSION")},
        "rootUri": uri,
        "workspaceFolders": [{"uri": uri, "name": name}],
        "capabilities": {
            "general": {"positionEncodings": ["utf-16", "utf-8"]},
            "textDocument": {
                "synchronization": {
                    "dynamicRegistration": false,
                    "willSave": false,
                    "willSaveWaitUntil": false,
                    "didSave": true,
                },
                "publishDiagnostics": {"relatedInformation": false, "versionSupport": true},
                "hover": {"dynamicRegistration": false, "contentFormat": ["markdown", "plaintext"]},
                "definition": {"dynamicRegistration": false, "linkSupport": false},
                "references": {"dynamicRegistration": false},
                "documentSymbol": {
                    "dynamicRegistration": false,
                    "hierarchicalDocumentSymbolSupport": true,
                },
                "completion": {
                    "dynamicRegistration": false,
                    "contextSupport": true,
                    "completionItem": {
                        "snippetSupport": true,
                        "documentationFormat": ["markdown", "plaintext"],
                        "deprecatedSupport": true,
                        "insertReplaceSupport": true,
                        "labelDetailsSupport": true,
                    },
                },
                "signatureHelp": {
                    "dynamicRegistration": false,
                    "signatureInformation": {
                        "documentationFormat": ["markdown", "plaintext"],
                        "parameterInformation": {"labelOffsetSupport": true},
                        "activeParameterSupport": true,
                    },
                },
                "rename": {"dynamicRegistration": false, "prepareSupport": false},
                "formatting": {"dynamicRegistration": false},
                "rangeFormatting": {"dynamicRegistration": false},
                "codeAction": {
                    "dynamicRegistration": false,
                    "isPreferredSupport": true,
                    "disabledSupport": true,
                    "codeActionLiteralSupport": {
                        "codeActionKind": {"valueSet": [
                            "quickfix", "refactor", "refactor.extract", "refactor.inline",
                            "refactor.rewrite", "source", "source.organizeImports", "source.fixAll",
                        ]},
                    },
                },
            },
            "workspace": {
                "applyEdit": true,
                "configuration": true,
                "workspaceFolders": true,
                "workspaceEdit": {"documentChanges": true},
                "executeCommand": {"dynamicRegistration": false},
            },
            "window": {"workDoneProgress": true},
        },
    })
}

/// The one-character trigger characters a server lists under `capabilities.<provider>.<field>`.
fn trigger_chars(result: &Value, provider: &str, field: &str) -> Vec<char> {
    result["capabilities"][provider][field]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .filter_map(|s| {
                    let mut chars = s.chars();
                    let c = chars.next()?;
                    chars.next().is_none().then_some(c)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The trigger characters an `initialize` result declares: completion, parameter help, and
/// parameter help again while it is shown.
pub fn triggers(result: &Value) -> (Vec<char>, Vec<char>, Vec<char>) {
    (
        trigger_chars(result, "completionProvider", "triggerCharacters"),
        trigger_chars(result, "signatureHelpProvider", "triggerCharacters"),
        trigger_chars(result, "signatureHelpProvider", "retriggerCharacters"),
    )
}

/// The encoding and the sync mode a server answered with in its `initialize` result.
/// Returns `(encoding, incremental)`. Without a `positionEncoding` the encoding is UTF-16.
pub fn negotiated(result: &Value) -> (Encoding, bool) {
    let caps = result.get("capabilities");
    let encoding = caps
        .and_then(|caps| caps.get("positionEncoding"))
        .and_then(Value::as_str)
        .and_then(Encoding::from_server)
        .unwrap_or(Encoding::Utf16);
    let sync = caps.and_then(|caps| caps.get("textDocumentSync"));
    let kind = match sync {
        Some(Value::Number(number)) => number.as_i64(),
        Some(options) => options.get("change").and_then(Value::as_i64),
        None => None,
    };
    (encoding, kind == Some(2))
}

fn pos_json(text: Option<&str>, pos: LspPos, enc: Encoding) -> Value {
    let (line, character) = match text {
        Some(text) => char_pos_to_wire(text, pos, enc),
        None => (pos.line, pos.col),
    };
    json!({"line": line, "character": character})
}

fn range_json(text: Option<&str>, range: LspRange, enc: Encoding) -> Value {
    json!({
        "start": pos_json(text, range.start, enc),
        "end": pos_json(text, range.end, enc),
    })
}

fn format_options() -> Value {
    json!({"tabSize": 4, "insertSpaces": true})
}

/// Builds the request for an editor call: `(method, params)`. `uri` is the document's URI;
/// `text` is its current text, used to convert positions. `diagnostics` are the document's
/// last published diagnostics as raw JSON, for code actions.
pub fn request_for(
    call: &LspCall,
    uri: &str,
    text: &str,
    enc: Encoding,
    diagnostics: &[Value],
) -> (&'static str, Value) {
    let document = json!({"uri": uri});
    let at = |pos: LspPos| pos_json(Some(text), pos, enc);
    match &call.kind {
        LspCallKind::Hover { pos } => (
            "textDocument/hover",
            json!({"textDocument": document, "position": at(*pos)}),
        ),
        LspCallKind::Definition { pos } => (
            "textDocument/definition",
            json!({"textDocument": document, "position": at(*pos)}),
        ),
        LspCallKind::References { pos } => (
            "textDocument/references",
            json!({
                "textDocument": document,
                "position": at(*pos),
                "context": {"includeDeclaration": true},
            }),
        ),
        LspCallKind::Completion { pos, trigger } => {
            let context = match trigger {
                Some(ch) => json!({"triggerKind": 2, "triggerCharacter": ch.to_string()}),
                None => json!({"triggerKind": 1}),
            };
            (
                "textDocument/completion",
                json!({"textDocument": document, "position": at(*pos), "context": context}),
            )
        }
        LspCallKind::SignatureHelp { pos } => (
            "textDocument/signatureHelp",
            json!({"textDocument": document, "position": at(*pos)}),
        ),
        LspCallKind::Rename { pos, new_name } => (
            "textDocument/rename",
            json!({"textDocument": document, "position": at(*pos), "newName": new_name}),
        ),
        LspCallKind::Format { range: None } => (
            "textDocument/formatting",
            json!({"textDocument": document, "options": format_options()}),
        ),
        LspCallKind::Format { range: Some(range) } => (
            "textDocument/rangeFormatting",
            json!({
                "textDocument": document,
                "range": range_json(Some(text), *range, enc),
                "options": format_options(),
            }),
        ),
        LspCallKind::CodeActions { range } => {
            let overlapping: Vec<&Value> = diagnostics
                .iter()
                .filter(|diag| lines_overlap(diag, *range))
                .collect();
            (
                "textDocument/codeAction",
                json!({
                    "textDocument": document,
                    "range": range_json(Some(text), *range, enc),
                    "context": {"diagnostics": overlapping},
                }),
            )
        }
        LspCallKind::Symbols => (
            "textDocument/documentSymbol",
            json!({"textDocument": document}),
        ),
        LspCallKind::ExecuteCommand { command, arguments } => (
            "workspace/executeCommand",
            json!({"command": command, "arguments": arguments}),
        ),
    }
}

/// Whether a raw diagnostic's lines overlap the editor range. Works on lines only, which is
/// enough to pick the diagnostics a code action is about.
fn lines_overlap(diag: &Value, range: LspRange) -> bool {
    let start = diag.pointer("/range/start/line").and_then(Value::as_u64);
    let end = diag.pointer("/range/end/line").and_then(Value::as_u64);
    match (start, end) {
        (Some(start), Some(end)) => {
            start <= u64::from(range.end.line) && end >= u64::from(range.start.line)
        }
        _ => false,
    }
}

/// Converts a server answer to a reply. `Ok(None)` means there is nothing to tell the editor.
/// `Err` means the answer did not have the expected shape.
pub fn reply_for(
    call: &LspCall,
    value: Value,
    enc: Encoding,
    text_of: &TextOf<'_>,
) -> Result<Option<LspReply>, String> {
    let path = call.path.clone();
    let version = call.version;
    let own_text = text_of(&path);
    let own = own_text.as_deref();
    match &call.kind {
        LspCallKind::Hover { .. } => {
            let hover: Option<Hover> = parse(value, "hover")?;
            let text = hover
                .map(|hover| hover_text(hover.contents))
                .unwrap_or_default();
            Ok(Some(LspReply::Hover {
                path,
                version,
                text,
            }))
        }
        LspCallKind::Definition { .. } => {
            let response: Option<GotoDefinitionResponse> = parse(value, "definition")?;
            let items = match response {
                None => Vec::new(),
                Some(GotoDefinitionResponse::Scalar(loc)) => locations(vec![loc], enc, text_of),
                Some(GotoDefinitionResponse::Array(locs)) => locations(locs, enc, text_of),
                Some(GotoDefinitionResponse::Link(links)) => {
                    let locs = links
                        .into_iter()
                        .map(|link| LspLocation::new(link.target_uri, link.target_selection_range))
                        .collect();
                    locations(locs, enc, text_of)
                }
            };
            Ok(Some(LspReply::Locations {
                path,
                version,
                kind: LocationKind::Definition,
                items,
            }))
        }
        LspCallKind::Symbols => {
            let response: Option<DocumentSymbolResponse> = parse(value, "documentSymbol")?;
            let mut items = Vec::new();
            match response {
                None => {}
                Some(DocumentSymbolResponse::Nested(symbols)) => {
                    nested_symbols(&symbols, "", own, enc, &mut items);
                }
                Some(DocumentSymbolResponse::Flat(symbols)) => {
                    for symbol in symbols {
                        let range = range_to_core(own, symbol.location.range, enc);
                        items.push(SymbolC {
                            name: symbol.name,
                            kind: symbol_kind(symbol.kind).to_string(),
                            pos: range.start,
                            container: symbol.container_name.unwrap_or_default(),
                        });
                    }
                    items.sort_by_key(|item| item.pos);
                }
            }
            Ok(Some(LspReply::Symbols { path, items }))
        }
        LspCallKind::References { .. } => {
            let locs: Option<Vec<LspLocation>> = parse(value, "references")?;
            let items = locations(locs.unwrap_or_default(), enc, text_of);
            Ok(Some(LspReply::Locations {
                path,
                version,
                kind: LocationKind::References,
                items,
            }))
        }
        LspCallKind::Completion { pos, .. } => {
            let response: Option<CompletionResponse> = parse(value, "completion")?;
            let items = match response {
                None => Vec::new(),
                Some(CompletionResponse::Array(items)) => items,
                Some(CompletionResponse::List(list)) => list.items,
            };
            let items = items
                .iter()
                .map(|item| completion_item(item, own, *pos, enc))
                .collect();
            Ok(Some(LspReply::Completion {
                path,
                version,
                items,
            }))
        }
        LspCallKind::SignatureHelp { .. } => {
            let help: Option<SignatureHelp> = parse(value, "signature help")?;
            let (signatures, active_signature, active_param) = match help {
                None => (Vec::new(), None, None),
                Some(help) => {
                    let active_signature = help.active_signature.map(|index| index as usize);
                    let active_param = help.active_parameter;
                    let sigs = help
                        .signatures
                        .iter()
                        .map(signature_info)
                        .collect::<Vec<_>>();
                    let signature_param = active_signature
                        .and_then(|index| help.signatures.get(index))
                        .and_then(|sig| sig.active_parameter)
                        .or(active_param)
                        .map(|index| index as usize);
                    (sigs, active_signature, signature_param)
                }
            };
            Ok(Some(LspReply::SignatureHelp {
                path,
                version,
                signatures,
                active_signature,
                active_param,
            }))
        }
        LspCallKind::Rename { .. } => {
            let edit: Option<LspWorkspaceEdit> = parse(value, "rename")?;
            let edits = edit
                .map(|edit| workspace_edit(&edit, enc, text_of))
                .unwrap_or_default();
            Ok(Some(LspReply::WorkspaceEdit { edits }))
        }
        LspCallKind::Format { .. } => {
            let edits: Option<Vec<TextEdit>> = parse(value, "formatting")?;
            let edits = edits
                .unwrap_or_default()
                .iter()
                .map(|edit| text_edit(own, edit, enc))
                .collect();
            Ok(Some(LspReply::FormatEdits {
                path,
                version,
                edits,
            }))
        }
        LspCallKind::CodeActions { .. } => {
            let actions: Option<Vec<CodeActionOrCommand>> = parse(value, "code action")?;
            let items = actions
                .unwrap_or_default()
                .iter()
                .filter_map(|action| code_action(action, enc, text_of))
                .collect();
            Ok(Some(LspReply::CodeActions { items }))
        }
        LspCallKind::ExecuteCommand { .. } => Ok(None),
    }
}

/// Converts a `textDocument/publishDiagnostics` payload. Diagnostics without a severity count as
/// warnings.
pub fn diagnostics(
    params: Value,
    enc: Encoding,
    text_of: &TextOf<'_>,
) -> Result<Option<LspReply>, String> {
    let params: PublishDiagnosticsParams = parse(params, "publishDiagnostics")?;
    let Some(path) = uri_to_path(params.uri.as_str()) else {
        return Ok(None);
    };
    let text = text_of(&path);
    let items = params
        .diagnostics
        .iter()
        .map(|diag| diagnostic(diag, text.as_deref(), enc))
        .collect();
    Ok(Some(LspReply::Diagnostics {
        path,
        version: params.version.and_then(|v| u64::try_from(v).ok()),
        items,
    }))
}

fn parse<T: serde::de::DeserializeOwned>(value: Value, what: &str) -> Result<T, String> {
    serde_json::from_value(value).map_err(|err| format!("unexpected {what} response: {err}"))
}

fn range_to_core(text: Option<&str>, range: lsp_types::Range, enc: Encoding) -> LspRange {
    match text {
        Some(text) => wire_range_to_char(
            text,
            (range.start.line, range.start.character),
            (range.end.line, range.end.character),
            enc,
        ),
        None => LspRange::new(
            LspPos::new(range.start.line, range.start.character),
            LspPos::new(range.end.line, range.end.character),
        ),
    }
}

fn text_edit(text: Option<&str>, edit: &TextEdit, enc: Encoding) -> TextEditC {
    TextEditC {
        range: range_to_core(text, edit.range, enc),
        text: edit.new_text.clone(),
    }
}

/// Flattens nested symbols into `out` in document order, each after its parent, with the names
/// of the symbols it is inside.
fn nested_symbols(
    symbols: &[DocumentSymbol],
    container: &str,
    text: Option<&str>,
    enc: Encoding,
    out: &mut Vec<SymbolC>,
) {
    let mut sorted: Vec<&DocumentSymbol> = symbols.iter().collect();
    sorted.sort_by_key(|symbol| (symbol.range.start.line, symbol.range.start.character));
    for symbol in sorted {
        let range = range_to_core(text, symbol.selection_range, enc);
        out.push(SymbolC {
            name: symbol.name.clone(),
            kind: symbol_kind(symbol.kind).to_string(),
            pos: range.start,
            container: container.to_string(),
        });
        if let Some(children) = &symbol.children {
            let inner = if container.is_empty() {
                symbol.name.clone()
            } else {
                format!("{container} › {}", symbol.name)
            };
            nested_symbols(children, &inner, text, enc, out);
        }
    }
}

/// A symbol kind as text.
fn symbol_kind(kind: SymbolKind) -> &'static str {
    const NAMES: &[(SymbolKind, &str)] = &[
        (SymbolKind::FILE, "file"),
        (SymbolKind::MODULE, "module"),
        (SymbolKind::NAMESPACE, "namespace"),
        (SymbolKind::PACKAGE, "package"),
        (SymbolKind::CLASS, "class"),
        (SymbolKind::METHOD, "method"),
        (SymbolKind::PROPERTY, "property"),
        (SymbolKind::FIELD, "field"),
        (SymbolKind::CONSTRUCTOR, "constructor"),
        (SymbolKind::ENUM, "enum"),
        (SymbolKind::INTERFACE, "interface"),
        (SymbolKind::FUNCTION, "function"),
        (SymbolKind::VARIABLE, "variable"),
        (SymbolKind::CONSTANT, "constant"),
        (SymbolKind::STRING, "string"),
        (SymbolKind::NUMBER, "number"),
        (SymbolKind::BOOLEAN, "boolean"),
        (SymbolKind::ARRAY, "array"),
        (SymbolKind::OBJECT, "object"),
        (SymbolKind::KEY, "key"),
        (SymbolKind::NULL, "null"),
        (SymbolKind::ENUM_MEMBER, "enum member"),
        (SymbolKind::STRUCT, "struct"),
        (SymbolKind::EVENT, "event"),
        (SymbolKind::OPERATOR, "operator"),
        (SymbolKind::TYPE_PARAMETER, "type parameter"),
    ];
    NAMES
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or("symbol", |(_, name)| name)
}

fn locations(locs: Vec<LspLocation>, enc: Encoding, text_of: &TextOf<'_>) -> Vec<Location> {
    locs.into_iter()
        .filter_map(|loc| {
            let path = uri_to_path(loc.uri.as_str())?;
            let text = text_of(&path);
            let range = range_to_core(text.as_deref(), loc.range, enc);
            Some(Location { path, range })
        })
        .collect()
}

fn hover_text(contents: HoverContents) -> String {
    match contents {
        HoverContents::Scalar(item) => marked_string_to_plain(&item),
        HoverContents::Array(items) => items
            .iter()
            .map(marked_string_to_plain)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        HoverContents::Markup(markup) => markup_to_plain(&markup.kind, &markup.value),
    }
}

fn completion_kind(kind: Option<CompletionItemKind>) -> String {
    const NAMES: &[(CompletionItemKind, &str)] = &[
        (CompletionItemKind::TEXT, "text"),
        (CompletionItemKind::METHOD, "method"),
        (CompletionItemKind::FUNCTION, "function"),
        (CompletionItemKind::CONSTRUCTOR, "constructor"),
        (CompletionItemKind::FIELD, "field"),
        (CompletionItemKind::VARIABLE, "variable"),
        (CompletionItemKind::CLASS, "class"),
        (CompletionItemKind::INTERFACE, "interface"),
        (CompletionItemKind::MODULE, "module"),
        (CompletionItemKind::PROPERTY, "property"),
        (CompletionItemKind::UNIT, "unit"),
        (CompletionItemKind::VALUE, "value"),
        (CompletionItemKind::ENUM, "enum"),
        (CompletionItemKind::KEYWORD, "keyword"),
        (CompletionItemKind::SNIPPET, "snippet"),
        (CompletionItemKind::COLOR, "color"),
        (CompletionItemKind::FILE, "file"),
        (CompletionItemKind::REFERENCE, "reference"),
        (CompletionItemKind::FOLDER, "folder"),
        (CompletionItemKind::ENUM_MEMBER, "enum member"),
        (CompletionItemKind::CONSTANT, "constant"),
        (CompletionItemKind::STRUCT, "struct"),
        (CompletionItemKind::EVENT, "event"),
        (CompletionItemKind::OPERATOR, "operator"),
        (CompletionItemKind::TYPE_PARAMETER, "type parameter"),
    ];
    kind.and_then(|kind| NAMES.iter().find(|(known, _)| *known == kind))
        .map_or_else(String::new, |(_, name)| (*name).to_string())
}

/// The identifier span ending at `pos` in `text`, as a range. Used when a completion item has no
/// `textEdit`: the server's `insertText` then replaces the word being typed.
fn word_before(text: Option<&str>, pos: LspPos) -> LspRange {
    let Some(text) = text else {
        return LspRange::new(pos, pos);
    };
    let line = line_text(text, pos.line);
    let chars: Vec<char> = line.chars().take(pos.col as usize).collect();
    let word = chars
        .iter()
        .rev()
        .take_while(|ch| ch.is_alphanumeric() || **ch == '_')
        .count();
    let start = pos.col.saturating_sub(word as u32);
    LspRange::new(LspPos::new(pos.line, start), pos)
}

fn completion_item(
    item: &LspCompletionItem,
    text: Option<&str>,
    cursor: LspPos,
    enc: Encoding,
) -> CompletionItem {
    let insert = match &item.text_edit {
        Some(lsp_types::CompletionTextEdit::Edit(edit)) => text_edit(text, edit, enc),
        Some(lsp_types::CompletionTextEdit::InsertAndReplace(edit)) => TextEditC {
            range: range_to_core(text, edit.insert, enc),
            text: edit.new_text.clone(),
        },
        None => TextEditC {
            range: word_before(text, cursor),
            text: item
                .insert_text
                .clone()
                .unwrap_or_else(|| item.label.clone()),
        },
    };
    let extra_edits = item
        .additional_text_edits
        .iter()
        .flatten()
        .map(|edit| text_edit(text, edit, enc))
        .collect();
    CompletionItem {
        label: item.label.clone(),
        kind: completion_kind(item.kind),
        detail: item.detail.clone().unwrap_or_default(),
        insert,
        extra_edits,
        snippet: item.insert_text_format == Some(lsp_types::InsertTextFormat::SNIPPET),
    }
}

fn documentation_text(doc: &Documentation) -> String {
    match doc {
        Documentation::String(text) => text.trim().to_string(),
        Documentation::MarkupContent(markup) => markup_to_plain(&markup.kind, &markup.value),
    }
}

/// Substring of a signature label given as UTF-16 offsets.
fn utf16_slice(label: &str, start: u32, end: u32) -> String {
    let units: Vec<u16> = label.encode_utf16().collect();
    let start = (start as usize).min(units.len());
    let end = (end as usize).clamp(start, units.len());
    String::from_utf16_lossy(&units[start..end])
}

fn signature_info(sig: &lsp_types::SignatureInformation) -> SignatureInfo {
    let params = sig
        .parameters
        .iter()
        .flatten()
        .map(|param| SignatureParam {
            label: match &param.label {
                ParameterLabel::Simple(text) => text.clone(),
                ParameterLabel::LabelOffsets([start, end]) => utf16_slice(&sig.label, *start, *end),
            },
        })
        .collect();
    SignatureInfo {
        label: sig.label.clone(),
        doc: sig
            .documentation
            .as_ref()
            .map(documentation_text)
            .unwrap_or_default(),
        params,
    }
}

/// Converts a workspace edit. Text is read through `text_of` for every file, so positions are
/// converted with that file's own lines. Resource operations (create, rename, delete) are not
/// applied and are logged.
pub fn workspace_edit(edit: &LspWorkspaceEdit, enc: Encoding, text_of: &TextOf<'_>) -> FileEdits {
    let mut out: FileEdits = Vec::new();
    let mut add = |uri: &Uri, edits: Vec<TextEditC>| {
        let Some(path) = uri_to_path(uri.as_str()) else {
            tracing::warn!("workspace edit for a non-file uri: {}", uri.as_str());
            return;
        };
        match out.iter_mut().find(|(known, _)| *known == path) {
            Some((_, list)) => list.extend(edits),
            None => out.push((path, edits)),
        }
    };
    if let Some(changes) = &edit.changes {
        let mut sorted: Vec<(&Uri, &Vec<TextEdit>)> = changes.iter().collect();
        sorted.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        for (uri, edits) in sorted {
            let text = uri_to_path(uri.as_str()).and_then(|path| text_of(&path));
            let converted = edits
                .iter()
                .map(|e| text_edit(text.as_deref(), e, enc))
                .collect();
            add(uri, converted);
        }
    }
    let documents: Vec<&lsp_types::TextDocumentEdit> = match &edit.document_changes {
        None => Vec::new(),
        Some(DocumentChanges::Edits(list)) => list.iter().collect(),
        Some(DocumentChanges::Operations(ops)) => ops
            .iter()
            .filter_map(|op| match op {
                DocumentChangeOperation::Edit(document) => Some(document),
                DocumentChangeOperation::Op(_) => {
                    tracing::warn!("file create, rename and delete are not applied yet");
                    None
                }
            })
            .collect(),
    };
    for document in documents {
        let uri = &document.text_document.uri;
        let text = uri_to_path(uri.as_str()).and_then(|path| text_of(&path));
        let converted = document
            .edits
            .iter()
            .map(|edit| match edit {
                OneOf::Left(edit) => text_edit(text.as_deref(), edit, enc),
                OneOf::Right(AnnotatedTextEdit {
                    text_edit: edit, ..
                }) => text_edit(text.as_deref(), edit, enc),
            })
            .collect();
        add(uri, converted);
    }
    out.retain(|(_, edits)| !edits.is_empty());
    out
}

fn code_action(
    action: &CodeActionOrCommand,
    enc: Encoding,
    text_of: &TextOf<'_>,
) -> Option<CodeActionC> {
    match action {
        CodeActionOrCommand::Command(command) => Some(CodeActionC {
            title: command.title.clone(),
            edit: None,
            command: Some((
                command.command.clone(),
                command.arguments.clone().unwrap_or_default(),
            )),
        }),
        CodeActionOrCommand::CodeAction(action) => {
            if action.disabled.is_some() {
                return None;
            }
            let edit = action
                .edit
                .as_ref()
                .map(|edit| workspace_edit(edit, enc, text_of))
                .filter(|files| !files.is_empty());
            let command = action.command.as_ref().map(|command| {
                (
                    command.command.clone(),
                    command.arguments.clone().unwrap_or_default(),
                )
            });
            // Actions that need a server round trip to resolve (no edit, no command) are not
            // offered: applying them would do nothing.
            if edit.is_none() && command.is_none() {
                return None;
            }
            Some(CodeActionC {
                title: action.title.clone(),
                edit,
                command,
            })
        }
    }
}

fn diagnostic(diag: &LspDiagnostic, text: Option<&str>, enc: Encoding) -> Diagnostic {
    let severity = match diag.severity {
        Some(DiagnosticSeverity::ERROR) => Severity::Error,
        Some(DiagnosticSeverity::INFORMATION) => Severity::Information,
        Some(DiagnosticSeverity::HINT) => Severity::Hint,
        _ => Severity::Warning,
    };
    let code = diag.code.as_ref().map(|code| match code {
        NumberOrString::Number(number) => number.to_string(),
        NumberOrString::String(text) => text.clone(),
    });
    Diagnostic {
        range: range_to_core(text, diag.range, enc),
        severity,
        message: diag.message.clone(),
        source: diag.source.clone(),
        code,
    }
}
