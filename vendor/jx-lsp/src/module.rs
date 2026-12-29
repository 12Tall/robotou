//! Source loading and dependency order, shared independently of the backend.
use crate::lexer::{Error, Pos};
use crate::safety::functions::{self, Scope};
use crate::stdlib::StandardModule;
use crate::syntax::{ImportDecl, ImportName, Program, parse_unlinked as parse};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct ModuleError {
    pub source: String,
    pub error: Error,
    pub origin: Origin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    File,
    Compile,
    Runtime,
}

// Paths may contain newlines or terminal escapes. Only escape diagnostic
// labels, never the paths used to resolve imports or identify modules.
pub(crate) fn diagnostic_text(text: &str) -> String {
    let mut label = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            label.extend(ch.escape_default());
        } else {
            label.push(ch);
        }
    }
    label
}

impl ModuleError {
    pub fn new(source: &str, mut error: Error) -> Self {
        error.message = diagnostic_text(&error.message);
        Self {
            source: diagnostic_text(source),
            error,
            origin: Origin::Compile,
        }
    }

    pub fn runtime(source: &str, error: Error) -> Self {
        Self {
            origin: Origin::Runtime,
            ..Self::new(source, error)
        }
    }

    pub fn at_start(source: &str, message: impl Into<String>) -> Self {
        Self {
            origin: Origin::File,
            ..Self::new(source, Pos { line: 1, col: 1 }.error(message))
        }
    }
}

impl fmt::Display for ModuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.origin == Origin::File {
            return write!(f, "{}: {}", self.source, self.error.message);
        }
        write!(
            f,
            "{}:{}: {}",
            self.source, self.error.pos, self.error.message
        )
    }
}

pub type ModuleResult<T> = Result<T, ModuleError>;

#[derive(Clone)]
pub struct Import {
    pub target: PathBuf,
    pub names: Vec<ImportName>,
}

#[derive(Clone)]
pub struct Module {
    pub path: Option<PathBuf>, // None for a virtual entry.
    pub source: String,
    pub imports: Vec<Import>,
    pub exports: HashSet<String>,
    pub(crate) loans: Scope,
    // Source trust boundary, recorded before borrows are lowered.
    pub(crate) trust: crate::safety::trust::Record,
    pub(crate) builtins: &'static [crate::stdlib::Builtin],
    pub parents: HashMap<String, crate::syntax::Parent>,
    pub components: HashMap<String, crate::syntax::Composition>,
    // Declaring class -> method -> private receiver field. Inheritance
    // follows the same parent chain as for ordinary method implementations.
    pub forwards: HashMap<String, HashMap<String, String>>,
    pub interfaces: HashMap<String, Vec<crate::syntax::InterfaceMethod>>,
    // Direct nominal implementations after resolving the colon list.
    pub implements: HashMap<String, Vec<(String, Pos)>>,
    // Compiler-only bindings for inherited annotations and defaults. These
    // names cannot be spelled by source code and are never re-exported.
    pub hidden: Vec<(String, PathBuf, String)>,
    // Item fingerprints of a language-server entry, with its module flags.
    pub(crate) shape: Option<std::rc::Rc<(crate::syntax::Shape, u8)>>,
    pub body: Vec<crate::syntax::Stmt>,
}

pub struct ModuleGraph {
    // DFS postorder: dependencies first, the entry last. A session may supply
    // dependencies that were already loaded and initialized in a previous graph.
    pub modules: Vec<Module>,
}

#[derive(Clone, Copy)]
enum State {
    Visiting(usize), // Index in the DFS stack.
    Loaded(usize),
    Cached,
}

// Share only immutable source bytes across isolated VMs, never parsed values.
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use crate::host::file::Source as SourceText;
#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
type SourceText = String;

pub(crate) struct FileSource {
    path: PathBuf,
    source: String,
    text: SourceText,
}

struct Pending {
    module: Module,
    nullable_syntax: bool,
    recovery_syntax: bool,
    module_loans: bool,
    loan_functions: HashSet<Pos>,
    base: PathBuf,
    imports: std::vec::IntoIter<ImportDecl>,
}

impl Pending {
    fn new(program: Program, source: String, path: Option<PathBuf>, base: PathBuf) -> Self {
        // Module-wide syntax flags that change how bodies are lowered.
        let flags = u8::from(program.nullable_syntax)
            | u8::from(program.recovery_syntax) << 1
            | u8::from(program.module_loans) << 2;
        Self {
            nullable_syntax: program.nullable_syntax,
            recovery_syntax: program.recovery_syntax,
            module_loans: program.module_loans,
            loan_functions: program.loan_functions,
            module: Module {
                loans: Scope::default(),
                trust: Default::default(),
                path,
                source,
                imports: Vec::new(),
                exports: program.exports,
                builtins: &[],
                parents: program.parents,
                components: program.components,
                forwards: HashMap::new(),
                interfaces: program.interfaces,
                implements: HashMap::new(),
                hidden: Vec::new(),
                shape: program.shape.map(|shape| std::rc::Rc::new((shape, flags))),
                body: program.body,
            },
            base,
            imports: program.imports.into_iter(),
        }
    }

    fn standard(
        path: PathBuf,
        name: String,
        module: StandardModule,
        collection: Option<crate::syntax::Collection>,
    ) -> ModuleResult<Self> {
        let (program, builtins) = match module {
            StandardModule::Collections => {
                let program = match collection {
                    Some(spec) => spec.program().map_err(|e| ModuleError::new(&name, e))?,
                    None => Program::default(),
                };
                let builtins: &'static [_] =
                    if collection.is_some_and(crate::syntax::Collection::uses_string_hash) {
                        &[crate::stdlib::Builtin::HashString]
                    } else {
                        &[]
                    };
                (program, builtins)
            }
            StandardModule::Source(text, functions) => {
                let program = parse(text).map_err(|e| ModuleError::new(&name, e))?;
                (program, functions)
            }
            StandardModule::Builtins(functions) => (Program::default(), functions),
        };
        let mut pending = Self::new(program, name, Some(path), PathBuf::new());
        pending.module.builtins = builtins;
        pending
            .module
            .exports
            .extend(builtins.iter().map(|f| f.name().to_owned()));
        Ok(pending)
    }
}

impl FileSource {
    pub(crate) fn contents(&self) -> &str {
        &self.text
    }

    fn read(path: PathBuf, source: String) -> ModuleResult<Self> {
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        let text =
            SourceText::read(&path).map_err(|e| ModuleError::at_start(&source, e.to_string()))?;
        #[cfg(not(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        )))]
        let text = {
            let metadata =
                fs::metadata(&path).map_err(|e| ModuleError::at_start(&source, e.to_string()))?;
            if !metadata.is_file() {
                return Err(ModuleError::at_start(&source, "not a regular source file"));
            }

            fs::read_to_string(&path).map_err(|e| ModuleError::at_start(&source, e.to_string()))?
        };
        Ok(Self { path, source, text })
    }

    fn entry(&self) -> ModuleResult<Pending> {
        Self::parse_entry(&self.path, &self.source, &self.text)
    }

    fn parse_entry(path: &Path, source: &str, text: &str) -> ModuleResult<Pending> {
        Self::parse_shaped(path, source, text, false)
    }

    fn parse_shaped(path: &Path, source: &str, text: &str, shape: bool) -> ModuleResult<Pending> {
        let (program, builtins) = if path.extension().is_some_and(|ext| ext == "proto") {
            crate::proto::compile(text).map_err(|e| ModuleError::new(source, e))?
        } else {
            (
                crate::syntax::parse_unlinked_shaped(text, shape)
                    .map_err(|e| ModuleError::new(source, e))?,
                &[][..],
            )
        };
        let base = path
            .parent()
            .expect("canonical file path has a parent")
            .to_path_buf();
        let mut pending = Pending::new(
            program,
            diagnostic_text(source),
            Some(path.to_owned()),
            base,
        );
        pending.module.builtins = builtins;
        Ok(pending)
    }
}

const SOURCE_EXT: &str = "jx";

pub(crate) fn is_source_path(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == SOURCE_EXT)
}

// The editor may have opened a new file before it exists on disk. Keep the
// canonical directory identity shared with imports from saved modules.
pub(crate) fn editor_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || !is_source_path(path) {
        return None;
    }
    let actual = fs::canonicalize(path).ok().or_else(|| {
        Some(
            fs::canonicalize(path.parent()?)
                .ok()?
                .join(path.file_name()?),
        )
    })?;
    is_source_path(&actual).then_some(actual)
}

pub(crate) type Overlay<'a> = dyn FnMut(&Path) -> Option<std::rc::Rc<str>> + 'a;

fn resolve_path(
    base: &Path,
    spec: &str,
    overlay: &mut Option<&mut Overlay<'_>>,
) -> Result<PathBuf, String> {
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return Err(format!(
            "import path '{spec}' must start with './' or '../'"
        ));
    }
    let mut path = base.join(spec);
    if spec.ends_with('/') || matches!(spec.rsplit('/').next(), Some("." | "..")) {
        return Err(format!("import path '{spec}' must name a .jx file"));
    }
    match path.extension() {
        Some(ext) if ext != SOURCE_EXT && ext != "proto" => {
            return Err(format!(
                "import path '{spec}' must use the .jx extension or explicitly name a .proto file"
            ));
        }
        Some(_) => {}
        None => {
            path.set_extension(SOURCE_EXT);
        }
    }
    let canonical = match fs::canonicalize(&path) {
        Ok(path) => path,
        Err(e) => {
            if let Some(lookup) = overlay
                && let Some(candidate) = editor_path(&path)
                && lookup(&candidate).is_some()
            {
                return Ok(candidate);
            }
            return Err(format!(
                "cannot resolve import '{spec}' ({}): {e}",
                path.display()
            ));
        }
    };
    if canonical.extension() != path.extension() {
        let ext = if spec.ends_with(".proto") {
            "proto"
        } else {
            SOURCE_EXT
        };
        return Err(format!(
            "import path '{spec}' resolves to {}; expected a .{ext} file",
            canonical.display()
        ));
    }
    Ok(canonical)
}

impl FileSource {
    pub(crate) fn proto_text(path: &Path) -> ModuleResult<impl std::ops::Deref<Target = str>> {
        let source = path.display().to_string();
        let canonical =
            fs::canonicalize(path).map_err(|e| ModuleError::at_start(&source, e.to_string()))?;
        if path.extension().is_none_or(|ext| ext != "proto")
            || path.extension() != canonical.extension()
        {
            return Err(ModuleError::at_start(&source, "expected a .proto file"));
        }
        Ok(Self::read(canonical, source)?.text)
    }

    pub(crate) fn open(path: &Path) -> ModuleResult<Self> {
        let source = path.display().to_string();
        if !is_source_path(path) {
            return Err(ModuleError::at_start(&source, "expected a .jx file"));
        }
        let canonical =
            fs::canonicalize(path).map_err(|e| ModuleError::at_start(&source, e.to_string()))?;
        if !is_source_path(&canonical) {
            return Err(ModuleError::at_start(
                &source,
                format!(
                    "source path resolves to {}; expected a .jx file",
                    canonical.display()
                ),
            ));
        }
        Self::read(canonical, source)
    }

    pub(crate) fn coroutine_graph(&self) -> ModuleResult<ModuleGraph> {
        self.task_graph(false)
    }

    pub(crate) fn task_graph(&self, network: bool) -> ModuleResult<ModuleGraph> {
        let entry = self.entry()?;
        // Reject before loan lowering erases the lifetime information. This
        // mode cannot yet prove a borrow is safe across a suspension point.
        if entry.module_loans
            || !entry.loan_functions.is_empty()
            || entry
                .imports
                .as_slice()
                .iter()
                .any(|item| !network || item.path != "std.net")
        {
            return Err(ModuleError::at_start(
                &entry.module.source,
                "coroutines require a single module without imports or borrows",
            ));
        }
        ModuleGraph::load(entry, None, |_| None)
    }
}

impl ModuleGraph {
    pub fn from_file(path: &Path) -> ModuleResult<Self> {
        Self::load(FileSource::open(path)?.entry()?, None, |_| None)
    }

    // Type hints use the formatter's in-memory entry, including migrations,
    // while imports and cycle checks still use the canonical file identity.
    pub(crate) fn from_file_text(path: &Path, source: &str, text: &str) -> ModuleResult<Self> {
        Self::load(FileSource::parse_entry(path, source, text)?, None, |_| None)
    }

    /// Load an editor buffer, reusing dependencies prepared by an earlier graph
    /// while their text and everything they import are unchanged (jx-lsp).
    pub(crate) fn from_buffer_cached(
        path: &Path,
        uri: &str,
        text: &str,
        lookup: &mut Overlay<'_>,
        cache: &mut Cache,
    ) -> ModuleResult<Self> {
        Self::load_sources(
            FileSource::parse_shaped(path, uri, text, true)?,
            None,
            |_| None,
            Some(lookup),
            Some(cache),
        )
    }

    pub fn from_program<'a>(
        program: Program,
        source: &str,
        base: &Path,
        session: Option<&Scope>,
        cached: impl Fn(&Path) -> Option<&'a Scope>,
    ) -> ModuleResult<Self> {
        Self::load(
            Pending::new(program, source.into(), None, base.into()),
            session,
            cached,
        )
    }

    fn load<'a>(
        entry: Pending,
        session: Option<&Scope>,
        cached: impl Fn(&Path) -> Option<&'a Scope>,
    ) -> ModuleResult<Self> {
        Self::load_sources(entry, session, cached, None, None)
    }

    fn load_sources<'a>(
        entry: Pending,
        session: Option<&Scope>,
        cached: impl Fn(&Path) -> Option<&'a Scope>,
        mut overlay: Option<&mut Overlay<'_>>,
        mut reuse: Option<&mut Cache>,
    ) -> ModuleResult<Self> {
        // Texts of freshly parsed dependencies, recorded in the cache on success.
        let mut parsed: HashMap<PathBuf, Option<std::rc::Rc<str>>> = HashMap::new();
        if let Some(cache) = &mut reuse {
            cache.checked.clear();
            cache.restored.clear();
        }
        let mut states = HashMap::new();
        if let Some(path) = &entry.module.path {
            states.insert(path.clone(), State::Visiting(0));
        }
        let mut stack = vec![entry];
        let mut modules: Vec<Module> = Vec::new();
        while let Some(current) = stack.last_mut() {
            let Some(import) = current.imports.next() else {
                let pending = stack.pop().unwrap();
                let mut finished = pending.module;
                // Validate in postorder, before either backend sees the body.
                // A cached dependency must use its original summary, never a
                // fresh parse of a file that might have changed on disk.
                let previous = if finished.path.is_none() {
                    session
                } else {
                    None
                };
                functions::prepare(
                    &mut finished,
                    pending.nullable_syntax,
                    pending.module_loans,
                    pending.loan_functions,
                    previous,
                    |path| match states[path] {
                        State::Loaded(index) => &modules[index].loans,
                        State::Cached => cached(path).expect("cached dependency"),
                        State::Visiting(_) => unreachable!(),
                    },
                )
                .map_err(|e| ModuleError::new(&finished.source, e))?;
                finished.loans.results.syntax = pending.recovery_syntax;
                if let Some(path) = &finished.path {
                    states.insert(path.clone(), State::Loaded(modules.len()));
                }
                modules.push(finished);
                continue;
            };
            // File identities are canonical absolute paths. Only registered
            // standard modules get a relative key, never passed to the OS.
            let mut standard = crate::stdlib::lookup(&import.path);
            let target = if let Some(spec) = import.collection {
                PathBuf::from(format!("std.collections/{}", spec.name()))
            } else if let Some(StandardModule::Source(_, functions)) = standard
                && !functions.is_empty()
                && import
                    .names
                    .iter()
                    .all(|name| functions.iter().any(|op| op.name() == name.exported))
            {
                // Mixed standard modules have no initializers. A builtin-only
                // import need not link their classes or formatting code. Keep
                // a distinct cache key so a later import can load the source.
                standard = Some(StandardModule::Builtins(functions));
                PathBuf::from(&import.path).join("builtins")
            } else if standard.is_some() {
                PathBuf::from(&import.path)
            } else if import.path.starts_with("std.") {
                return Err(ModuleError::new(
                    &current.module.source,
                    import
                        .pos
                        .error(format!("unknown standard module '{}'", import.path)),
                ));
            } else {
                resolve_path(&current.base, &import.path, &mut overlay).map_err(|message| {
                    ModuleError::new(&current.module.source, import.pos.error(message))
                })?
            };
            current.module.imports.push(Import {
                target: target.clone(),
                names: import.names,
            });
            match states.get(&target) {
                Some(State::Loaded(_) | State::Cached) => {}
                Some(&State::Visiting(start)) => {
                    let source = current.module.source.clone();
                    let cycle = stack[start..]
                        .iter()
                        .filter_map(|p| p.module.path.as_ref())
                        .chain(std::iter::once(&target))
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    return Err(ModuleError::new(
                        &source,
                        import
                            .pos
                            .error(format!("circular import detected: {cycle}")),
                    ));
                }
                None if cached(&target).is_some() => {
                    states.insert(target, State::Cached);
                }
                None => {
                    if let Some(cache) = &mut reuse
                        && cache.restore(&target, &mut overlay, &mut states, &mut modules)
                    {
                        continue;
                    }
                    let pending = if let Some(module) = standard {
                        parsed.insert(target.clone(), None);
                        Pending::standard(target.clone(), import.path, module, import.collection)?
                    } else if let Some(lookup) = &mut overlay
                        && let Some(text) = lookup(&target)
                    {
                        parsed.insert(target.clone(), Some(text.clone()));
                        FileSource::parse_entry(&target, &target.display().to_string(), &text)?
                    } else {
                        let file = FileSource::read(target.clone(), target.display().to_string())?;
                        parsed.insert(target.clone(), Some(std::rc::Rc::from(file.contents())));
                        file.entry()?
                    };
                    states.insert(target, State::Visiting(stack.len()));
                    stack.push(pending);
                }
            }
        }
        if let Some(cache) = reuse {
            for module in &modules {
                if let Some(path) = &module.path
                    && let Some(text) = parsed.remove(path)
                {
                    cache.store(path, text, module);
                }
            }
        }
        Ok(Self { modules })
    }
}

/// Prepared dependencies from earlier graphs. An entry is reused only while
/// its text is unchanged and every module it imports is itself reusable.
/// Standard modules are part of the binary and never change.
#[derive(Default)]
pub(crate) struct Cache {
    entries: HashMap<PathBuf, Cached>,
    // Validity of entries during one load: each file is read at most once.
    checked: HashMap<PathBuf, bool>,
    // Dependencies taken from the cache by the latest load.
    restored: HashSet<PathBuf>,
    // Standalone results of edited files' functions, by key.
    functions: HashMap<PathBuf, HashMap<u64, crate::safety::Prior>>,
    // Each stored entry gets a fresh stamp: equal stamps, equal modules.
    stamps: u64,
}

struct Cached {
    // None for a standard module.
    text: Option<std::rc::Rc<str>>,
    module: Module,
    imports: Vec<PathBuf>,
    // Standalone safety results, recorded after a successful check.
    analysis: Option<Vec<crate::safety::Prior>>,
    stamp: u64,
}

impl Cache {
    fn store(&mut self, path: &Path, text: Option<std::rc::Rc<str>>, module: &Module) {
        let imports = module.imports.iter().map(|i| i.target.clone()).collect();
        self.stamps += 1;
        self.entries.insert(
            path.to_path_buf(),
            Cached {
                text,
                module: module.clone(),
                imports,
                analysis: None,
                stamp: self.stamps,
            },
        );
    }

    fn current(path: &Path, overlay: &mut Option<&mut Overlay<'_>>) -> Option<std::rc::Rc<str>> {
        if let Some(lookup) = overlay
            && let Some(text) = lookup(path)
        {
            return Some(text);
        }
        fs::read_to_string(path).ok().map(std::rc::Rc::from)
    }

    fn valid(&mut self, path: &Path, overlay: &mut Option<&mut Overlay<'_>>) -> bool {
        if let Some(&known) = self.checked.get(path) {
            return known;
        }
        // Mark first: a cycle cannot be cached, but stop rather than recurse.
        self.checked.insert(path.to_path_buf(), false);
        let Some(entry) = self.entries.get(path) else {
            return false;
        };
        let same = match &entry.text {
            None => true,
            Some(text) => Self::current(path, overlay).as_deref() == Some(&**text),
        };
        let imports = entry.imports.clone();
        let ok = same && imports.iter().all(|dep| self.valid(dep, overlay));
        self.checked.insert(path.to_path_buf(), ok);
        ok
    }

    /// Push `target` and its unloaded imports in postorder, when all reusable.
    fn restore(
        &mut self,
        target: &Path,
        overlay: &mut Option<&mut Overlay<'_>>,
        states: &mut HashMap<PathBuf, State>,
        modules: &mut Vec<Module>,
    ) -> bool {
        if !self.valid(target, overlay) {
            return false;
        }
        // A reusable module never imports one still being visited. Shared
        // imports are visited once, or layered graphs explode.
        fn blocked<'c>(
            cache: &'c Cache,
            path: &'c Path,
            states: &HashMap<PathBuf, State>,
            seen: &mut HashSet<&'c Path>,
        ) -> bool {
            if !seen.insert(path) {
                return false;
            }
            match states.get(path) {
                Some(State::Visiting(_)) => true,
                Some(_) => false,
                None => cache.entries[path]
                    .imports
                    .iter()
                    .any(|dep| blocked(cache, dep, states, seen)),
            }
        }
        if blocked(self, target, states, &mut HashSet::new()) {
            return false;
        }
        fn push(
            cache: &Cache,
            path: &Path,
            states: &mut HashMap<PathBuf, State>,
            modules: &mut Vec<Module>,
            restored: &mut Vec<PathBuf>,
        ) {
            if states.contains_key(path) {
                return;
            }
            let entry = &cache.entries[path];
            for dep in &entry.imports {
                push(cache, dep, states, modules, restored);
            }
            states.insert(path.to_path_buf(), State::Loaded(modules.len()));
            modules.push(entry.module.clone());
            restored.push(path.to_path_buf());
        }
        let mut restored = vec![];
        push(self, target, states, modules, &mut restored);
        self.restored.extend(restored);
        true
    }

    /// Recorded standalone results for `graph`: restored modules, and the
    /// entry's functions while every module before it is a known version.
    pub(crate) fn prior(&self, graph: &ModuleGraph) -> crate::safety::Reuse {
        use std::hash::{Hash, Hasher};
        let mut reuse = crate::safety::Reuse::default();
        let Some((entry, deps)) = graph.modules.split_last() else {
            return reuse;
        };
        let mut print = std::hash::DefaultHasher::new();
        let mut known = true;
        for (i, module) in deps.iter().enumerate() {
            let entry = module
                .path
                .as_ref()
                .and_then(|p| Some((p, self.entries.get(p)?)));
            let Some((path, cached)) = entry else {
                known = false;
                reuse.ids.push(None);
                continue;
            };
            (path, cached.stamp).hash(&mut print);
            let mut id = std::hash::DefaultHasher::new();
            (path, cached.stamp).hash(&mut id);
            reuse.ids.push(Some(id.finish()));
            if self.restored.contains(path)
                && let Some(results) = &cached.analysis
            {
                reuse.modules.insert(i, results.clone());
            }
        }
        if known
            && let Some(path) = &entry.path
            && let Some(functions) = self.functions.get(path)
        {
            reuse.functions = functions.clone();
        }
        reuse.print = known.then(|| print.finish());
        reuse
    }

    /// Keep results of analysed dependencies; each matches its entry, freshly
    /// stored or validly restored. The entry (last) may be an edited version
    /// of a cached dependency, so only its functions are kept, by key.
    pub(crate) fn record(
        &mut self,
        paths: &[Option<PathBuf>],
        produced: HashMap<usize, Vec<crate::safety::Prior>>,
        functions: HashMap<u64, crate::safety::Prior>,
    ) {
        for (i, results) in produced {
            if i + 1 < paths.len()
                && let Some(Some(path)) = paths.get(i)
                && let Some(entry) = self.entries.get_mut(path)
            {
                entry.analysis = Some(results);
            }
        }
        if let Some(Some(path)) = paths.last()
            && !functions.is_empty()
        {
            self.functions.insert(path.clone(), functions);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub struct Fixture(pub PathBuf);

    impl Fixture {
        pub fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let path = std::env::temp_dir().join(format!(
                    "jx-module-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("{e}"),
                }
            }
        }

        pub fn write(&self, path: &str, source: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, source).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // Reuse needs the module's text and everything it imports unchanged.
    #[test]
    fn cached_dependencies_are_reused_only_while_their_imports_are_unchanged() {
        let fx = Fixture::new();
        let c = fx.write("c.jx", "export fn deep() => 1\n");
        let b = fx.write(
            "b.jx",
            "import { deep } from './c'\nexport fn mid() => deep()\n",
        );
        let side = fx.write("side.jx", "export fn other() => 2\n");
        let main = fx.write("main.jx", "");
        let text =
            "import { mid } from './b'\nimport { other } from './side'\nprint(mid(), other())\n";
        let mut cache = Cache::default();
        let load = |cache: &mut Cache| {
            let graph =
                ModuleGraph::from_buffer_cached(&main, "main.jx", text, &mut |_| None, cache)
                    .unwrap();
            let mut restored: Vec<_> = cache.restored.iter().cloned().collect();
            restored.sort();
            (graph.modules.len(), restored)
        };
        assert_eq!(load(&mut cache), (4, vec![]));
        let mut all = vec![b.clone(), c.clone(), side.clone()];
        all.sort();
        assert_eq!(load(&mut cache), (4, all));
        // A change two imports deep invalidates the chain, not the side module.
        fx.write("c.jx", "export fn deep() => 3\n");
        assert_eq!(load(&mut cache), (4, vec![side.clone()]));
        // Results are never recorded for the entry, which may be an edited copy.
        let paths = vec![Some(c.clone()), Some(main.clone())];
        cache.entries.insert(
            main.clone(),
            Cached {
                text: None,
                module: cache.entries[&c].module.clone(),
                imports: vec![],
                analysis: None,
                stamp: 0,
            },
        );
        let sample = crate::safety::Prior::sample;
        cache.record(
            &paths,
            HashMap::from([(0, vec![sample()]), (1, vec![sample()])]),
            HashMap::from([(7, sample())]),
        );
        assert!(cache.entries[&c].analysis.is_some());
        assert!(cache.entries[&main].analysis.is_none());
        // Its functions are kept by key instead.
        assert!(cache.functions[&main].contains_key(&7));
    }

    #[test]
    fn relative_paths_use_the_importing_file_and_default_to_jx() {
        let f = Fixture::new();
        let math = f.write("math.jx", "export const n = 7;");
        f.write("math.js", "export const n = 8;");
        for spec in ["../math", "../math.jx"] {
            let entry = f.write("sub/main.jx", &format!("import {{n,}} from '{spec}';"));
            let graph = ModuleGraph::from_file(&entry).unwrap();
            assert_eq!(graph.modules.len(), 2);
            assert_eq!(graph.modules[0].path, Some(math.canonicalize().unwrap()));
        }
        for spec in [
            "./math.js",
            "./math.txt",
            "math",
            &math.display().to_string(),
        ] {
            let program = parse(&format!("\nimport {{n}} from '{spec}';")).unwrap();
            let err = ModuleGraph::from_program(program, "<test>", &f.0, None, |_| None)
                .err()
                .unwrap();
            assert!(err.to_string().starts_with("<test>:2:1: "));
            assert!(err.error.message.contains("import path"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn deduplicates_symlinks_and_checks_the_canonical_extension() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let original = f.write("original.jx", "export const n = 1;");
        symlink(original, f.0.join("alias.jx")).unwrap();
        let main = f.write(
            "main.jx",
            "import {n} from './alias'; import {} from './original';",
        );
        assert_eq!(ModuleGraph::from_file(&main).unwrap().modules.len(), 2);

        let wrong_target = f.write("other.js", "export const n = 2;");
        let wrong_link = f.0.join("wrong.jx");
        symlink(wrong_target, &wrong_link).unwrap();
        let main = f.write("main.jx", "import {n} from './wrong';");
        for path in [&main, &wrong_link] {
            let err = ModuleGraph::from_file(path).err().unwrap();
            assert!(err.error.message.contains("expected a .jx file"), "{err}");
            assert!(err.error.message.contains("other.js"), "{err}");
        }
        let wrong_name = f.0.join("alias.js");
        symlink(f.0.join("original.jx"), &wrong_name).unwrap();
        let err = ModuleGraph::from_file(&wrong_name).err().unwrap();
        assert!(err.error.message.contains("expected a .jx file"), "{err}");
    }

    #[test]
    fn diagnostic_labels_escape_controls_without_changing_module_identity() {
        let f = Fixture::new();
        let entry = f.write("中文\n\x1b.jx", "import {} from './missing\\nfile';");
        let error = ModuleGraph::from_file(&entry).err().unwrap().to_string();
        assert!(!error.contains(char::is_control), "{error:?}");
        assert!(error.contains(r"中文\n\u{1b}.jx:1:1:"));
        assert!(error.contains(r"./missing\nfile"));

        let dep = f.write("missing\nfile.jx", "export const answer = 42;");
        let graph = ModuleGraph::from_file(&entry).unwrap();
        assert_eq!(graph.modules[0].path, Some(dep.canonicalize().unwrap()));
        assert!(graph.modules[0].source.ends_with(r"missing\nfile.jx"));
    }

    #[test]
    fn detects_cycle_with_full_path_and_closing_import_location() {
        let f = Fixture::new();
        let a = f.write("a.jx", "import {} from './b';");
        let b = f.write("b.jx", "import {} from './c';");
        let c = f.write("c.jx", "\n  import {} from './a.jx';");
        let err = ModuleGraph::from_file(&a).err().unwrap().to_string();
        let [a, b, c] = [a, b, c].map(|path| path.canonicalize().unwrap().display().to_string());
        assert_eq!(
            err,
            format!("{c}:2:3: circular import detected: {a} -> {b} -> {c} -> {a}")
        );
    }
}
