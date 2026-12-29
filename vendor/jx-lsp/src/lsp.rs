//! Single-threaded stdio server. Only framed JSON-RPC goes to stdout.
mod document;
mod wire;

use crate::diagnostic::quote;
use crate::module::{ModuleError, ModuleGraph};
use crate::value::Value;
use crate::vm::Mistake;
use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::rc::Rc;
use wire::{Message, error, field, send, text};

const USAGE: &str =
    "usage: jx-lsp [--stdio]  (or jx lsp [--stdio])\nStart the JX language server on stdin/stdout.";

pub fn run(args: &[String]) -> Result<(), String> {
    match args {
        [flag] if flag == "--version" || flag == "-V" => {
            println!("jx-lsp {}", env!("CARGO_PKG_VERSION"))
        }
        [flag] if flag == "--help" || flag == "-h" => println!("{USAGE}"),
        [] | [_] if args.is_empty() || args[0] == "--stdio" => {
            serve(io::stdin().lock(), io::stdout().lock(), false)
                .map_err(|e| format!("jx-lsp: {e}"))?;
        }
        [stdio, scope] if stdio == "--stdio" && scope == "--buffer-only" => {
            serve(io::stdin().lock(), io::stdout().lock(), true)
                .map_err(|e| format!("jx-lsp: {e}"))?;
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

#[derive(Default, PartialEq)]
enum State {
    #[default]
    Starting,
    Ready,
    Shutdown,
}

struct Document {
    path: Option<PathBuf>,
    version: i32,
    source: Rc<str>,
    imports: HashSet<PathBuf>,
    // Of the last check, sorted.
    warnings: Vec<Mistake>,
}

#[derive(Default)]
struct Server {
    state: State,
    // An older SSH host may not have a server. Never resolve its imports
    // against the client filesystem or infer modules from a partial cache.
    buffer_only: bool,
    root: Option<PathBuf>,
    // The client takes parameter labels as ranges.
    offsets: bool,
    docs: BTreeMap<Rc<str>, Document>,
    // Prepared dependencies reused across checks while unchanged.
    modules: crate::module::Cache,
    // Dependencies prepared for the VM by earlier checks.
    warm: crate::vm::Warm,
}

/// Serve one workspace over a private transport, without launching an executable.
pub fn serve(
    mut input: impl io::BufRead,
    mut out: impl Write,
    buffer_only: bool,
) -> io::Result<()> {
    let mut server = Server {
        buffer_only,
        ..Server::default()
    };
    while let Some(bytes) = wire::read(&mut input)? {
        let message = match Message::parse(&bytes) {
            Ok(message) => message,
            Err(code) => {
                error(&mut out, "null", code)?;
                continue;
            }
        };
        let Message { id, method, params } = message;
        if let Some(id) = id {
            match server.request(&method, &params) {
                Ok(result) => send(
                    &mut out,
                    &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
                )?,
                Err(code) => error(&mut out, &id, code)?,
            }
        } else if &*method == "exit" {
            if server.state != State::Shutdown {
                return Err(io::Error::other("exit before shutdown"));
            }
            break;
        } else if server.state == State::Ready {
            server.notify(&method, &params, &mut out)?;
        }
    }
    Ok(())
}

impl Server {
    fn request(&mut self, method: &str, params: &Value) -> Result<String, i32> {
        if self.state == State::Starting {
            if method != "initialize" {
                return Err(-32002);
            }
            self.state = State::Ready;
            self.root = text(params, "rootUri")
                .filter(|_| !self.buffer_only)
                .and_then(|uri| document::local_path(&uri))
                .and_then(|path| path.canonicalize().ok())
                .filter(|path| path.parent().is_some() && path.is_dir());
            let path = [
                "capabilities",
                "textDocument",
                "signatureHelp",
                "signatureInformation",
                "parameterInformation",
                "labelOffsetSupport",
            ];
            let support = path.iter().fold(params.clone(), |v, key| field(&v, key));
            self.offsets = matches!(support, Value::Bool(true));
            let legend = document::LEGEND;
            let version = env!("CARGO_PKG_VERSION");
            return Ok(format!(
                concat!(
                    r#"{{"capabilities":{{"positionEncoding":"utf-16","textDocumentSync":1,"#,
                    r#""documentFormattingProvider":true,"documentSymbolProvider":true,"#,
                    r#""completionProvider":{{"triggerCharacters":[".","/","\"","'"]}},"inlineCompletionProvider":true,"#,
                    r#""signatureHelpProvider":{{"triggerCharacters":["(",","]}},"#,
                    r#""hoverProvider":true,"definitionProvider":true,"referencesProvider":true,"#,
                    r#""renameProvider":{{"prepareProvider":true}},"#,
                    r#""codeActionProvider":{{"codeActionKinds":["quickfix"]}},"#,
                    r#""semanticTokensProvider":{{"legend":{{"tokenTypes":{},"tokenModifiers":[]}},"full":true}}}},"#,
                    r#""serverInfo":{{"name":"jx-lsp","version":"{}"}}}}"#
                ),
                legend, version
            ));
        }
        if self.state == State::Shutdown || method == "initialize" {
            return Err(-32600);
        }
        match method {
            "shutdown" => {
                self.state = State::Shutdown;
                Ok("null".into())
            }
            "textDocument/formatting"
            | "textDocument/completion"
            | "textDocument/inlineCompletion"
            | "textDocument/signatureHelp"
            | "textDocument/hover"
            | "textDocument/definition"
            | "textDocument/references"
            | "textDocument/rename"
            | "textDocument/prepareRename"
            | "textDocument/documentSymbol"
            | "textDocument/codeAction"
            | "textDocument/semanticTokens/full" => {
                let uri = text(&field(params, "textDocument"), "uri").ok_or(-32602)?;
                let doc = self.docs.get(&uri).ok_or(-32602)?;
                match method {
                    "textDocument/formatting" => Ok(document::formatting(&doc.source)),
                    "textDocument/documentSymbol" => Ok(document::symbols(&uri, &doc.source)),
                    "textDocument/semanticTokens/full" => Ok(document::highlight(&doc.source)),
                    "textDocument/codeAction" => {
                        let range = field(params, "range");
                        let byte = |key| {
                            let (line, column) = coordinates(&field(&range, key))?;
                            document::offset(&doc.source, line, column).ok_or(-32602)
                        };
                        let wanted = byte("start")?..byte("end")?;
                        // The client can ask for other kinds only.
                        let only = field(&field(params, "context"), "only");
                        let quickfix = only.array_elements().is_none_or(|kinds| {
                            let ours = |k: &Value| matches!(k, Value::Text(k) if &**k == "quickfix" || k.is_empty());
                            kinds.iter().any(ours)
                        });
                        let found = if quickfix { &doc.warnings[..] } else { &[] };
                        Ok(document::fixes(&uri, &doc.source, found, wanted))
                    }
                    _ => {
                        let (line, column) = coordinates(&field(params, "position"))?;
                        if method == "textDocument/completion" {
                            let trigger = text(&field(params, "context"), "triggerCharacter");
                            let quoted = matches!(trigger.as_deref(), Some("\"" | "'"));
                            document::complete(self, doc, line, column, quoted, &|receiver| {
                                document::members(self, &uri, receiver)
                            })
                            .ok_or(-32602)
                        } else if method == "textDocument/signatureHelp" {
                            let byte = document::offset(&doc.source, line, column).ok_or(-32602)?;
                            let pos = document::position(&doc.source, byte);
                            Ok(document::signature(self, &uri, pos)
                                .map_or("null".into(), |found| found.json(self.offsets)))
                        } else if method == "textDocument/inlineCompletion" {
                            let byte = document::offset(&doc.source, line, column).ok_or(-32602)?;
                            let text = if assist::in_literal(&doc.source, byte) {
                                None
                            } else {
                                document::predict(&doc.source, byte, &|receiver| {
                                    document::members(self, &uri, receiver)
                                })
                            };
                            Ok(document::inline(text))
                        } else {
                            document::query(self, &uri, method, params, line, column)
                        }
                    }
                }
            }
            _ => Err(-32601),
        }
    }

    fn notify(&mut self, method: &str, params: &Value, out: &mut impl Write) -> io::Result<()> {
        let info = field(params, "textDocument");
        let Some(uri) = text(&info, "uri") else {
            return Ok(());
        };
        let path = if method == "textDocument/didClose" {
            let Some(doc) = self.docs.remove(&uri) else {
                return Ok(());
            };
            publish(out, &uri, None, "")?;
            doc.path
        } else {
            let Value::Int(version) = field(&info, "version") else {
                return Ok(());
            };
            let source = match method {
                "textDocument/didOpen" => text(&info, "text"),
                "textDocument/didChange"
                    if self.docs.get(&uri).is_some_and(|old| version > old.version) =>
                {
                    wire::replacement(params)
                }
                _ => None,
            };
            let Some(source) = source else { return Ok(()) };
            let path = if self.buffer_only {
                None
            } else {
                document::file_path(&uri)
            };
            self.docs.insert(
                uri.clone(),
                Document {
                    path: path.clone(),
                    version,
                    source,
                    imports: HashSet::new(),
                    warnings: vec![],
                },
            );
            self.check(&uri, out)?;
            path
        };
        // Each graph records transitive imports, including a failing dependency.
        if let Some(path) = path {
            let affected: Vec<_> = self
                .docs
                .iter()
                .filter(|(key, doc)| **key != uri && doc.imports.contains(&path))
                .map(|(key, _)| key.clone())
                .collect();
            for other in affected {
                self.check(&other, out)?;
            }
        }
        Ok(())
    }

    fn check(&mut self, uri: &str, out: &mut impl Write) -> io::Result<()> {
        let Self {
            docs,
            modules,
            warm,
            ..
        } = self;
        let doc = &docs[uri];
        let mut imports = HashSet::new();
        let mut warnings = vec![];
        // The dependency fingerprint and outcome of a reusing check.
        #[cfg(debug_assertions)]
        let mut checked = None;
        let result = if let Some(path) = &doc.path {
            ModuleGraph::from_buffer_cached(
                path,
                uri,
                &doc.source,
                &mut |dep| {
                    imports.insert(dep.to_owned());
                    docs.values()
                        .find(|d| d.path.as_deref() == Some(dep))
                        .map(|d| d.source.clone())
                },
                modules,
            )
            .and_then(|graph| {
                let paths: Vec<_> = graph.modules.iter().map(|m| m.path.clone()).collect();
                let prior = modules.prior(&graph);
                #[cfg(debug_assertions)]
                let print = prior.print;
                let mut outcome = crate::safety::check_graph_warm(graph, prior, warm);
                if let Ok(pass) = &mut outcome {
                    // An inherited default belongs to another file.
                    pass.warnings.retain(|m| m.error.source == uri);
                    crate::vm::tidy(&mut pass.warnings);
                }
                #[cfg(debug_assertions)]
                {
                    checked = Some((print, verify::outcome(&outcome)));
                }
                let pass = outcome?;
                warnings = pass.warnings;
                modules.record(&paths, pass.produced, pass.produced_functions);
                Ok(())
            })
        } else {
            // An untitled buffer has no base directory for relative imports.
            crate::syntax::parse(&doc.source)
                .map(|_| ())
                .map_err(|e| ModuleError::new(uri, e))
        };
        // Reuse may change speed, never results: compare with a fresh check.
        #[cfg(debug_assertions)]
        if let (Some((print, got)), Some(path)) = (checked, &doc.path) {
            let lookup = &mut |dep: &std::path::Path| {
                docs.values()
                    .find(|d| d.path.as_deref() == Some(dep))
                    .map(|d| d.source.clone())
            };
            let fresh = verify::fresh(path, uri, &doc.source, lookup, print);
            assert!(
                verify::same(&fresh, &got),
                "incremental check differs from a fresh one:\n{got:?}\n{fresh:?}"
            );
        }
        let diagnostic = match result {
            Ok(()) => document::warnings(&doc.source, &warnings),
            Err(e) => document::diagnostic(uri, &doc.source, e),
        };
        publish(out, uri, Some(doc.version), &diagnostic)?;
        let doc = self.docs.get_mut(uri).unwrap();
        (doc.imports, doc.warnings) = (imports, warnings);
        Ok(())
    }
}

/// The line and character of an LSP position.
fn coordinates(position: &Value) -> Result<(usize, usize), i32> {
    let coordinate = |key| match field(position, key) {
        Value::Int(n) if n >= 0 => Ok(n as usize),
        _ => Err(-32602),
    };
    Ok((coordinate("line")?, coordinate("character")?))
}

fn publish(
    out: &mut impl Write,
    uri: &str,
    version: Option<i32>,
    diagnostic: &str,
) -> io::Result<()> {
    let version = version
        .map(|n| format!(r#","version":{n}"#))
        .unwrap_or_default();
    send(
        out,
        &format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":{}{version},"diagnostics":[{diagnostic}]}}}}"#,
            quote(uri)
        ),
    )
}

/// Editor services for the REPL: one in-memory buffer, the same completion
/// and colours as jx-lsp, and no file access beyond what jx-lsp would do.
pub(crate) mod assist {
    use super::*;

    const URI: &str = "repl:session";

    fn server(source: &str) -> Server {
        let mut server = Server::default();
        server.docs.insert(
            Rc::from(URI),
            Document {
                path: None,
                version: 0,
                source: Rc::from(source),
                imports: HashSet::new(),
                warnings: vec![],
            },
        );
        server
    }

    /// Sorted completion candidates at a byte offset of `source`.
    pub(crate) fn complete(source: &str, byte: usize) -> Vec<String> {
        let server = server(source);
        document::names_at(source, byte, &|receiver| {
            document::members(&server, URI, receiver)
        })
    }

    /// The names that code at a byte offset can use, without most keywords.
    pub(crate) fn in_scope(source: &str, byte: usize) -> Vec<String> {
        let mut names = complete(source, byte);
        names.retain(|name| !document::reserved(name));
        names
    }

    /// The byte offset of a position. JX has more line ends than `\n`.
    pub(crate) fn byte(source: &str, pos: crate::lexer::Pos) -> usize {
        document::byte(source, pos)
    }

    /// Names that continue the word before `byte`, most likely first.
    pub(crate) fn matching(source: &str, byte: usize) -> Vec<String> {
        let server = server(source);
        document::matching(source, byte, &|receiver| {
            document::members(&server, URI, receiver)
        })
    }

    /// The likely rest of the line at the end of `source`, outside literals.
    pub(crate) fn predict(source: &str) -> Option<String> {
        let server = server(source);
        document::predict(source, source.len(), &|receiver| {
            document::members(&server, URI, receiver)
        })
    }

    /// Colour spans as (start byte, end byte, jx-lsp token type).
    pub(crate) fn colors(source: &str) -> Vec<(usize, usize, u8)> {
        document::spans(source)
    }

    /// Hover text for the last declaration of `name` in `source`.
    pub(crate) fn describe(source: &str, name: &str) -> Option<String> {
        document::describe(source, name)
    }

    /// The innermost call open before `byte`.
    pub(crate) fn signature(source: &str, byte: usize) -> Option<document::Signature> {
        document::signature(&server(source), URI, document::position(source, byte))
    }

    /// Inside the path of an import, the part before `byte` and the standard
    /// modules that continue it.
    pub(crate) fn modules(source: &str, byte: usize) -> Option<(String, Vec<String>)> {
        let path = document::module_path(source, byte)?;
        let typed = &source[path.start..byte];
        let names = crate::stdlib::help::MODULES
            .iter()
            .map(|m| m.0)
            .filter(|name| path.end == byte && name.starts_with(typed))
            .map(String::from)
            .collect();
        Some((typed.into(), names))
    }

    /// True when `byte` is inside a string or comment, even an unterminated one.
    pub(crate) fn in_literal(source: &str, byte: usize) -> bool {
        let rest = source
            .get(document::lexed_end(source)..byte)
            .unwrap_or("")
            .trim_start();
        rest.starts_with(['\'', '"', '`'])
            || rest.starts_with("//")
            || rest.starts_with("/*")
            || document::spans(source)
                .iter()
                .any(|&(s, e, c)| matches!(c, 5 | 7) && s < byte && byte <= e)
    }
}

/// Debug builds compare every reusing check with a fresh one.
#[cfg(debug_assertions)]
mod verify {
    use crate::module::{ModuleGraph, ModuleResult};
    use crate::safety::{Analysis, Prior};
    use std::collections::HashMap;
    use std::path::Path;

    type Results = (HashMap<usize, Vec<Prior>>, HashMap<u64, Prior>, Vec<String>);
    pub(super) type Outcome = Result<Results, String>;

    pub(super) fn outcome(result: &ModuleResult<Analysis>) -> Outcome {
        match result {
            Ok(pass) => {
                let warnings = pass.warnings.iter();
                Ok((
                    pass.produced.clone(),
                    pass.produced_functions.clone(),
                    warnings.map(|m| m.error.to_string()).collect(),
                ))
            }
            Err(e) => Err(format!("{}:{}: {}", e.source, e.error.pos, e.error.message)),
        }
    }

    pub(super) fn fresh(
        path: &Path,
        uri: &str,
        text: &str,
        lookup: &mut crate::module::Overlay<'_>,
        print: Option<u64>,
    ) -> Outcome {
        let mut cache = crate::module::Cache::default();
        let graph = ModuleGraph::from_buffer_cached(path, uri, text, lookup, &mut cache)
            .expect("the same text loads again");
        let reuse = crate::safety::Reuse {
            print,
            ..Default::default()
        };
        let mut result = crate::safety::check_graph_reusing(graph, false, reuse);
        if let Ok(pass) = &mut result {
            pass.warnings.retain(|m| m.error.source == uri);
            crate::vm::tidy(&mut pass.warnings);
        }
        outcome(&result)
    }

    pub(super) fn same(a: &Outcome, b: &Outcome) -> bool {
        match (a, b) {
            (Ok((modules, functions, warnings)), Ok((other_modules, other_functions, other))) => {
                let lists = |x: &Vec<Prior>, y: &Vec<Prior>| {
                    x.len() == y.len() && x.iter().zip(y).all(|(p, q)| p.same(q))
                };
                warnings == other
                    && modules.len() == other_modules.len()
                    && modules
                        .iter()
                        .all(|(i, x)| other_modules.get(i).is_some_and(|y| lists(x, y)))
                    && functions.len() == other_functions.len()
                    && functions
                        .iter()
                        .all(|(k, p)| other_functions.get(k).is_some_and(|q| p.same(q)))
            }
            (Err(x), Err(y)) => x == y,
            _ => false,
        }
    }
}
