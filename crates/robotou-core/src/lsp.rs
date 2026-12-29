//! Language-server message types shared by the editor and the app. They are plain data, with no
//! dependency on `lsp-types`. Every position is a line plus a column counted in Rust `char`s;
//! the conversion to and from the protocol's UTF-16 or UTF-8 offsets happens in `robotou-lsp`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The language of a file from its extension, then its whole file name. Content-based detection
/// is in [`language_for_document`].
pub fn language_for_path(path: &Path) -> Option<&'static str> {
    if let Some(ext) = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
    {
        let language = match ext.as_str() {
            "jx" => Some("jx"),
            "rs" => Some("rust"),
            "py" | "pyw" => Some("python"),
            "ts" | "tsx" | "mts" | "cts" => Some("typescript"),
            "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
            "c" | "h" => Some("c"),
            "cpp" | "hpp" | "cc" | "cxx" | "hxx" => Some("cpp"),
            "go" => Some("go"),
            "toml" => Some("toml"),
            "json" | "jsonc" => Some("json"),
            "yaml" | "yml" => Some("yaml"),
            "sh" | "bash" | "zsh" | "ksh" => Some("bash"),
            "ps1" | "psm1" | "psd1" => Some("powershell"),
            "php" | "phtml" => Some("php"),
            "rb" | "rake" | "gemspec" | "ru" => Some("ruby"),
            "cmake" => Some("cmake"),
            "svelte" => Some("svelte"),
            "vue" => Some("vue"),
            "kt" | "kts" => Some("kotlin"),
            "swift" => Some("swift"),
            "hs" | "lhs" => Some("haskell"),
            "tf" | "tfvars" => Some("terraform"),
            "tex" | "sty" => Some("latex"),
            "typ" => Some("typst"),
            "ex" | "exs" => Some("elixir"),
            "md" | "markdown" | "mdown" | "mkd" => Some("markdown"),
            "html" | "htm" => Some("html"),
            "css" | "scss" | "less" => Some("css"),
            "lua" => Some("lua"),
            "java" => Some("java"),
            "cs" => Some("csharp"),
            "sql" => Some("sql"),
            "zig" | "zon" => Some("zig"),
            "dockerfile" => Some("dockerfile"),
            _ => None,
        };
        if language.is_some() {
            return language;
        }
    }
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    match name.as_str() {
        "dockerfile" | "containerfile" => Some("dockerfile"),
        "gemfile" | "rakefile" | "config.ru" => Some("ruby"),
        "makefile" | "gnumakefile" => Some("make"),
        "cmakelists.txt" => Some("cmake"),
        ".bashrc" | ".bash_profile" | ".bash_login" | ".profile" | ".zshrc" | ".zprofile" => {
            Some("bash")
        }
        _ if name.starts_with("dockerfile.") || name.starts_with("containerfile.") => {
            Some("dockerfile")
        }
        _ if name.ends_with(".mk") => Some("make"),
        _ => None,
    }
}

/// The language of a document: extension, file name, `#!` line, then Emacs or Vim modelines in
/// the first or last five lines. `None` means plain text.
pub fn language_for_document(path: &Path, text: &str) -> Option<&'static str> {
    language_for_path(path)
        .or_else(|| text.lines().next().and_then(language_from_shebang))
        .or_else(|| language_from_modelines(text))
}

fn language_name(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "jx" => Some("jx"),
        "rust" => Some("rust"),
        "python" | "python2" | "python3" | "py" => Some("python"),
        "typescript" | "typescriptreact" | "ts" | "tsx" => Some("typescript"),
        "javascript" | "javascriptreact" | "js" | "jsx" | "node" | "nodejs" => Some("javascript"),
        "c" => Some("c"),
        "cpp" | "c++" => Some("cpp"),
        "go" | "golang" => Some("go"),
        "toml" => Some("toml"),
        "json" | "jsonc" => Some("json"),
        "yaml" | "yml" => Some("yaml"),
        "sh" | "shell" | "bash" | "zsh" | "ksh" | "dash" => Some("bash"),
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" | "ps1" | "psm1" | "psd1" => {
            Some("powershell")
        }
        "ruby" | "rb" => Some("ruby"),
        "php" => Some("php"),
        "svelte" => Some("svelte"),
        "vue" => Some("vue"),
        "kotlin" => Some("kotlin"),
        "swift" => Some("swift"),
        "haskell" | "runhaskell" => Some("haskell"),
        "terraform" => Some("terraform"),
        "tex" | "latex" => Some("latex"),
        "typst" => Some("typst"),
        "elixir" => Some("elixir"),
        "markdown" | "md" => Some("markdown"),
        "html" => Some("html"),
        "css" | "scss" | "less" => Some("css"),
        "lua" => Some("lua"),
        "java" => Some("java"),
        "csharp" | "c#" | "cs" => Some("csharp"),
        "dockerfile" | "docker" => Some("dockerfile"),
        "sql" => Some("sql"),
        "zig" => Some("zig"),
        "make" | "makefile" => Some("make"),
        "cmake" => Some("cmake"),
        _ => None,
    }
}

fn language_from_shebang(line: &str) -> Option<&'static str> {
    let command = line.strip_prefix("#!")?.trim();
    let mut words = command.split_whitespace();
    let program = words.next()?.rsplit(['/', '\\']).next()?;
    let program = if program.eq_ignore_ascii_case("env") {
        words
            .find(|word| !word.starts_with('-') && !word.contains('='))?
            .rsplit(['/', '\\'])
            .next()?
    } else {
        program
    };
    language_name(program)
}

fn language_from_modelines(text: &str) -> Option<&'static str> {
    let lines: Vec<&str> = text.lines().collect();
    lines
        .iter()
        .take(5)
        .chain(lines.iter().rev().take(5))
        .find_map(|line| language_from_modeline(line))
}

fn language_from_modeline(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    if let Some(start) = lower.find("-*- ") {
        let rest = &lower[start + 4..];
        if let Some(end) = rest.find(" -*-") {
            let body = &rest[..end];
            let mode = body
                .split(';')
                .find_map(|part| part.trim().strip_prefix("mode:"))
                .unwrap_or(body)
                .trim();
            if let Some(language) = language_name(mode) {
                return Some(language);
            }
        }
    }
    let marker = lower
        .find("vim:")
        .map(|at| at + 4)
        .or_else(|| lower.find("vi:").map(|at| at + 3))?;
    lower[marker..]
        .split([' ', ':', ';'])
        .find_map(|word| {
            word.strip_prefix("filetype=")
                .or_else(|| word.strip_prefix("ft="))
        })
        .and_then(language_name)
}

/// A position in a document: zero-based line and zero-based char column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LspPos {
    /// Zero-based line.
    pub line: u32,
    /// Zero-based column in chars (not bytes, not UTF-16 units).
    pub col: u32,
}

impl LspPos {
    /// Creates a position.
    pub fn new(line: u32, col: u32) -> Self {
        Self { line, col }
    }
}

/// A half-open range between two positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LspRange {
    /// Start, inclusive.
    pub start: LspPos,
    /// End, exclusive.
    pub end: LspPos,
}

impl LspRange {
    /// Creates a range.
    pub fn new(start: LspPos, end: LspPos) -> Self {
        Self { start, end }
    }
}

/// A request from the editor to a language server. `version` is the buffer version the request
/// was made for; replies for older versions are dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspCall {
    /// The document.
    pub path: PathBuf,
    /// Buffer version when the request was made.
    pub version: u64,
    /// What to ask for.
    pub kind: LspCallKind,
}

/// The kinds of request an editor can make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LspCallKind {
    /// Documentation of the symbol at a position.
    Hover {
        /// Cursor position.
        pos: LspPos,
    },
    /// Where the symbol at a position is defined.
    Definition {
        /// Cursor position.
        pos: LspPos,
    },
    /// Every use of the symbol at a position.
    References {
        /// Cursor position.
        pos: LspPos,
    },
    /// Completion candidates at a position.
    Completion {
        /// Cursor position.
        pos: LspPos,
        /// The trigger character that opened the popup, if any.
        trigger: Option<char>,
    },
    /// Parameter help for the call around a position.
    SignatureHelp {
        /// Cursor position.
        pos: LspPos,
    },
    /// Rename the symbol at a position.
    Rename {
        /// Cursor position.
        pos: LspPos,
        /// The new name.
        new_name: String,
    },
    /// Format the document, or a range of it when `range` is given.
    Format {
        /// Range to format; `None` formats the whole document.
        range: Option<LspRange>,
    },
    /// Actions available for a range (usually the cursor, widened to diagnostics).
    CodeActions {
        /// The range to ask about.
        range: LspRange,
    },
    /// The symbols of the document (functions, types, …), for `@` in the palette.
    Symbols,
    /// Run a server command, as returned by a code action.
    ExecuteCommand {
        /// Command identifier.
        command: String,
        /// Arguments, passed through unchanged.
        arguments: Vec<serde_json::Value>,
    },
}

/// Document synchronisation sent by the editor. The manager keeps its own copy of each open
/// document's text, so it can convert positions and build full-text changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocSync {
    /// The document was opened (or created) with this text.
    Open {
        /// The document.
        path: PathBuf,
        /// Buffer version.
        version: u64,
        /// Full text.
        text: String,
        /// Language name, e.g. `rust`.
        language: String,
    },
    /// The document changed.
    Change {
        /// The document.
        path: PathBuf,
        /// New buffer version.
        version: u64,
        /// Edits in order. `None` as the range means the new text replaces the whole document.
        changes: Vec<(Option<LspRange>, String)>,
    },
    /// The document was saved.
    Save {
        /// The document.
        path: PathBuf,
    },
    /// The document was closed.
    Close {
        /// The document.
        path: PathBuf,
    },
}

/// Severity of a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Severity {
    /// A failure the language tool reports.
    Error,
    /// A likely problem.
    Warning,
    /// Information.
    Information,
    /// A hint or suggestion.
    Hint,
}

/// One diagnostic of a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Where it applies.
    pub range: LspRange,
    /// How serious it is.
    pub severity: Severity,
    /// Message text.
    pub message: String,
    /// Which tool reported it, e.g. `rustc`.
    pub source: Option<String>,
    /// The tool's code for it, e.g. `E0308`.
    pub code: Option<String>,
}

/// A location in a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    /// The file.
    pub path: PathBuf,
    /// The range inside it.
    pub range: LspRange,
}

/// Whether a location list holds definitions or references.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LocationKind {
    /// Result of go to definition.
    Definition,
    /// Result of find usages.
    References,
}

/// Kind of a completion candidate, as text (`function`, `variable`, ...).
pub type CompletionKind = String;

/// A text replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEditC {
    /// The range to replace.
    pub range: LspRange,
    /// The replacement text.
    pub text: String,
}

/// One completion candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionItem {
    /// The label shown in the popup.
    pub label: String,
    /// Kind, as text.
    pub kind: CompletionKind,
    /// Short detail, e.g. the type. Empty when the server gave none.
    pub detail: String,
    /// What to insert and where.
    pub insert: TextEditC,
    /// Further edits applied with the insertion (e.g. an import), in the same undo step. Plain
    /// text, never snippets.
    pub extra_edits: Vec<TextEditC>,
    /// `insert.text` is in the snippet syntax (`${1:name}`, `$0`, …), not plain text.
    #[serde(default)]
    pub snippet: bool,
}

/// One parameter of a signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureParam {
    /// The parameter label, as shown in the signature.
    pub label: String,
}

/// One signature of a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureInfo {
    /// The whole signature text.
    pub label: String,
    /// Documentation as plain text. Empty when none.
    pub doc: String,
    /// Parameters in order.
    pub params: Vec<SignatureParam>,
}

/// One symbol of a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolC {
    /// Its name, as the server gives it.
    pub name: String,
    /// Its kind, as text (`function`, `struct`, …).
    pub kind: String,
    /// Where its name is.
    pub pos: LspPos,
    /// The symbols it is inside (`impl App`, a module), outermost first, joined with ` › `;
    /// empty at the top level.
    pub container: String,
}

/// Edits to apply to each file, keyed by path.
pub type FileEdits = Vec<(PathBuf, Vec<TextEditC>)>;

/// A code action offered by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeActionC {
    /// Title shown in the list.
    pub title: String,
    /// Edit to apply, if the action carries one.
    pub edit: Option<FileEdits>,
    /// Command to run through `workspace/executeCommand`, if any.
    pub command: Option<(String, Vec<serde_json::Value>)>,
}

/// What the language servers answer. Sent to the editor as `PaneEvent::Lsp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LspReply {
    /// Diagnostics of a document; replaces the previous set for that document.
    Diagnostics {
        /// The document.
        path: PathBuf,
        /// Version the diagnostics were computed for, when the server says.
        version: Option<u64>,
        /// The diagnostics.
        items: Vec<Diagnostic>,
    },
    /// Hover documentation, as plain text.
    Hover {
        /// The document.
        path: PathBuf,
        /// Version of the request.
        version: u64,
        /// Plain text; code fences are kept as indented lines.
        text: String,
    },
    /// Definitions or references.
    Locations {
        /// The document the request was made in.
        path: PathBuf,
        /// Version of the request.
        version: u64,
        /// Which kind of list this is.
        kind: LocationKind,
        /// The locations.
        items: Vec<Location>,
    },
    /// Completion candidates.
    Completion {
        /// The document.
        path: PathBuf,
        /// Version of the request.
        version: u64,
        /// The candidates.
        items: Vec<CompletionItem>,
    },
    /// Parameter help.
    SignatureHelp {
        /// The document.
        path: PathBuf,
        /// Version of the request.
        version: u64,
        /// The signatures; empty when there is no call at the position.
        signatures: Vec<SignatureInfo>,
        /// Index into `signatures` of the active one.
        active_signature: Option<usize>,
        /// Index into the active signature's `params` of the active parameter.
        active_param: Option<usize>,
    },
    /// Edits the server wants applied across files (rename, code action, `workspace/applyEdit`).
    WorkspaceEdit {
        /// The edits.
        edits: FileEdits,
    },
    /// Formatting edits of one document. Dropped by the editor when the text has changed since.
    FormatEdits {
        /// The document.
        path: PathBuf,
        /// Version of the request.
        version: u64,
        /// The edits, in the text as it was at the request.
        edits: Vec<TextEditC>,
    },
    /// The symbols of a document, in document order, nested ones after their parent.
    Symbols {
        /// The document.
        path: PathBuf,
        /// The symbols.
        items: Vec<SymbolC>,
    },
    /// Code actions for a range.
    CodeActions {
        /// The actions, in server order.
        items: Vec<CodeActionC>,
    },
    /// The characters a language's server asked to be triggered by, sent once it has started.
    /// Each is one character (longer ones from a server are dropped).
    Triggers {
        /// The language, as [`language_for_path`] names it.
        language: String,
        /// Typing one of these asks for completions.
        completion: Vec<char>,
        /// Typing one of these asks for parameter help.
        signature: Vec<char>,
        /// Typing one of these asks again while parameter help is shown.
        signature_retrigger: Vec<char>,
    },
    /// A missing default server that robotou may install after one answer.
    InstallQuestion {
        /// The configured language.
        language: String,
        /// The missing command.
        server: String,
    },
    /// A short status for the status line, e.g. `rust-analyzer not found`.
    Status {
        /// The text.
        message: String,
    },
    /// An error to show the user.
    Error {
        /// The text.
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_are_detected_in_the_decided_order() {
        let cases = [
            ("src/main.rs", "#!/usr/bin/python3\n", Some("rust")),
            ("Dockerfile", "", Some("dockerfile")),
            ("Makefile", "", Some("make")),
            ("CMakeLists.txt", "", Some("cmake")),
            (".bashrc", "", Some("bash")),
            ("script", "#!/usr/bin/python3\n", Some("python")),
            ("test.PS1", "", Some("powershell")),
            ("tools/Data.psd1", "", Some("powershell")),
            ("tools/Module.psm1", "", Some("powershell")),
            (
                "script",
                "#!/usr/bin/env -S pwsh -NoProfile",
                Some("powershell"),
            ),
            ("note", "# vim: set ft=ps1:", Some("powershell")),
            ("Gemfile", "", Some("ruby")),
            ("script", "#!/bin/bash -e\n", Some("bash")),
            ("script", "#!/usr/bin/env node\n", Some("javascript")),
            ("script", "#!/usr/bin/env -S python3 -u\n", Some("python")),
            ("note", "# -*- mode: yaml -*-\n", Some("yaml")),
            ("note", "# -*- lua -*-\n", Some("lua")),
            ("note", "one\ntwo\n# vim: set ft=sql:\n", Some("sql")),
            ("note", "// vi: filetype=zig\n", Some("zig")),
            ("README", "ordinary text\n", None),
        ];
        for (path, text, expected) in cases {
            assert_eq!(
                language_for_document(Path::new(path), text),
                expected,
                "{path}: {text:?}"
            );
        }
    }

    #[test]
    fn modelines_only_count_near_the_ends() {
        let middle =
            "one\ntwo\nthree\nfour\nfive\n# vim: ft=python\nseven\neight\nnine\nten\neleven\n";
        assert_eq!(language_for_document(Path::new("note"), middle), None);
    }

    #[test]
    fn types_round_trip_through_json() {
        let call = LspCall {
            path: PathBuf::from("src/main.rs"),
            version: 7,
            kind: LspCallKind::Completion {
                pos: LspPos::new(3, 4),
                trigger: Some('.'),
            },
        };
        let text = serde_json::to_string(&call).unwrap();
        let back: LspCall = serde_json::from_str(&text).unwrap();
        assert_eq!(back, call);

        let reply = LspReply::Status {
            message: "rust-analyzer not found".into(),
        };
        let text = serde_json::to_string(&reply).unwrap();
        assert_eq!(serde_json::from_str::<LspReply>(&text).unwrap(), reply);
    }
}
