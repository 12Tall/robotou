//! The index borrows linked bodies, including the compiler-generated
//! constructors and bridges. Imports point to cells, never to value snapshots.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Symbol {
    Global(usize),
    Function(usize),
    Scalar,
}
#[derive(Default)]
pub(super) struct Namespace<'a> {
    pub names: HashMap<&'a str, Symbol>,
    pub root_slots: usize,
}
pub(super) struct Function<'a> {
    pub module: usize,
    pub name: &'a str,
    pub params: &'a [Param],
    pub names: Vec<String>,
    pub body: &'a [Stmt],
    pub pos: Pos,
    pub plan: Option<Graph<'a>>,
    pub scalar_result: bool,
    pub mandatory: Vec<u64>,
    // Larger bodies still have their ordinary standalone CFG analysis.
    pub forwards: Option<usize>,
    pub pure: bool,
}
pub(super) struct Program<'a> {
    pub modules: &'a [Module],
    pub spaces: Vec<Namespace<'a>>,
    pub mutable: HashSet<usize>,
    pub routes: routes::Routes,
    pub functions: Vec<Function<'a>>,
}
impl<'a> Program<'a> {
    pub fn index(modules: &'a [Module]) -> ModuleResult<Self> {
        let mut program = Self {
            modules,
            spaces: vec![],
            mutable: HashSet::new(),
            routes: routes::Routes::default(),
            functions: vec![],
        };
        let mut paths = HashMap::new();
        let mut next_cell = 0;
        for (id, m) in modules.iter().enumerate() {
            program.routes.add(id, m);
            let mut space = Namespace::default();
            for &builtin in m.builtins {
                use crate::stdlib::Builtin::*;
                match builtin {
                    #[cfg(feature = "c-abi-probe")]
                    ProbeMix | ProbeSum => {
                        space.names.insert(builtin.name(), Symbol::Scalar);
                    }
                    Net(_)
                    | Industrial(_)
                    | Tui(_)
                    | Numeric(_)
                    | Regex(_)
                    | MakeDir
                    | RemoveDir
                    | ReadDir
                    | CurrentDir
                    | GetEnv
                    | RunProcess
                    | ReadText
                    | WriteTextNew
                    | ReplaceTextIfUnchanged
                    | JoinPath
                    | ReadStdin
                    | WriteStdout
                    | WriteStderr
                    | UnixMillis
                    | MonotonicNanos
                    | SecureI32
                    | ProcessId
                    | ArgCount
                    | Arg
                    | SetExitCode
                    | DeepEqual
                    | Min
                    | Max
                    | IsEven
                    | IsOdd
                    | Abs
                    | AbsI64
                    | AbsF64
                    | Clamp
                    | ClampI64
                    | ClampF64
                    | IsNaN
                    | IsFinite
                    | IsInfinite
                    | IsNormal
                    | IsSubnormal
                    | IsNegativeZero
                    | Floor
                    | Ceil
                    | Trunc
                    | Round
                    | Sqrt
                    | Elementary(_)
                    | IsAlphabetic
                    | IsAlphanumeric
                    | IsWhitespace
                    | QuoteChar
                    | Utf8Length
                    | Utf8ByteAt
                    | IsAscii
                    | ByteLength
                    | ByteAt
                    | Utf8Char
                    | HashString
                    | ToUpper
                    | ToLower
                    | CodeAt
                    | FromCode
                    | Buffer
                    | BorrowRead
                    | BorrowWrite
                    | Read
                    | Write
                    | Release
                    | Close
                    | TryClose
                    | Transfer
                    | TryTransfer
                    | State
                    | Slot
                    | Submit
                    | Pending
                    | Receive
                    | Cancel
                    | Status
                    | Shutdown
                    | StartScan
                    | StartMap
                    | PlanScan
                    | PlanReadScan
                    | PlanRangeScan
                    | PlanWriteMap
                    | PlanMap
                    | After
                    | AfterEither
                    | AfterBoth
                    | RunPlan
                    | RequestStop
                    | Join
                    | JoinFor
                    | SetDeadline
                    | CancelGroup
                    | Joined
                    | ResultBuffer => {
                        // Opaque handles and pending deliveries never hold JX
                        // containers or mutate their reference graph.
                        space.names.insert(builtin.name(), Symbol::Scalar);
                    }
                }
            }
            for import in &m.imports {
                if let Some(&dep) = paths.get(&import.target) {
                    for item in &import.names {
                        if let Some(sym) = program.symbol(dep, &item.exported) {
                            space.names.insert(&item.name, sym);
                        }
                    }
                }
            }
            for stmt in &m.body {
                match &stmt.kind {
                    Statement::Define(_, mutable, _) | Statement::DefinePattern(_, mutable, _) => {
                        for name in stmt.kind.declared_names() {
                            if *mutable {
                                program.mutable.insert(next_cell);
                            }
                            space.names.insert(name, Symbol::Global(next_cell));
                            space.root_slots += 1;
                            next_cell += 1;
                        }
                    }
                    Statement::Function(name, params, result, body) => {
                        space
                            .names
                            .insert(name, Symbol::Function(program.functions.len()));
                        program.functions.push(Function {
                            module: id,
                            name,
                            params,
                            names: params.iter().map(|p| p.name.clone()).collect(),
                            body,
                            pos: stmt.pos,
                            plan: None,
                            mandatory: vec![],
                            scalar_result: matches!(
                                result,
                                Type::I32
                                    | Type::I64
                                    | Type::U64
                                    | Type::Number
                                    | Type::Bool
                                    | Type::String
                            ),
                            forwards: None,
                            pure: false,
                        });
                    }
                    _ => {}
                }
            }
            for (alias, path, name) in &m.hidden {
                let symbol = if path == m.path.as_deref().unwrap_or(Path::new("")) {
                    space.names.get(name.as_str()).copied()
                } else {
                    paths.get(path).and_then(|&dep| program.symbol(dep, name))
                };
                if let Some(symbol) = symbol {
                    space.names.insert(alias, symbol);
                }
            }
            program.spaces.push(space);
            if let Some(path) = &m.path {
                paths.insert(path.clone(), id);
            }
        }
        Ok(program)
    }
    /// Charge every body's graph in id order and keep small acyclic ones.
    /// `known` gives the size of a body already found too large to keep.
    pub fn plan(
        &mut self,
        analysis: &mut Analysis,
        known: impl Fn(usize) -> Option<usize>,
    ) -> ModuleResult<Vec<Option<usize>>> {
        let mut sizes = Vec::with_capacity(self.functions.len());
        for id in 0..self.functions.len() {
            let f = &self.functions[id];
            let source = &self.modules[f.module].source;
            if let Some(size) = known(id) {
                analysis
                    .charge(size, f.pos)
                    .map_err(|e| ModuleError::new(source, e))?;
                sizes.push(Some(size));
                continue;
            }
            let graph =
                cfg::build(f.params, f.body).map_err(|pos| ModuleError::new(source, limit(pos)))?;
            let size = graph.nodes.len() + graph.slots.len();
            analysis
                .charge(size, f.pos)
                .map_err(|e| ModuleError::new(source, e))?;
            // Reverse construction makes lower node numbers later in a
            // straight-line or branching body. Never unroll a backedge.
            let small = graph.nodes.len() <= 64
                && graph.slots.len() <= 64
                && graph
                    .nodes
                    .iter()
                    .enumerate()
                    .all(|(pc, node)| node.next.iter().all(|&next| next < pc));
            if !small {
                sizes.push(Some(size));
                continue;
            }
            // Postdominators in reverse construction order. A write
            // after a join is mandatory even if neither arm is.
            let mut mandatory: Vec<u64> = vec![];
            for (pc, node) in graph.nodes.iter().enumerate() {
                let common = node
                    .next
                    .iter()
                    .map(|&n| mandatory[n])
                    .reduce(|a, b| a & b)
                    .unwrap_or(0);
                mandatory.push(common | (1u64 << pc));
            }
            sizes.push(None);
            let f = &mut self.functions[id];
            f.plan = Some(graph);
            f.mandatory = mandatory;
        }
        Ok(sizes)
    }
    pub fn symbol(&self, module: usize, name: &str) -> Option<Symbol> {
        self.spaces[module].names.get(name).copied()
    }
}
