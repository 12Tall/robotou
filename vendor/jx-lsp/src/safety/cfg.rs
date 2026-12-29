//! Statement-level control flow and lexical liveness for the safety pass.

use crate::lexer::Pos;
use crate::syntax::{Expr, Expression, Param, Statement, Stmt};
use std::collections::{HashMap, HashSet};

const MAX_NODES: usize = 8_192;
const MAX_SLOTS: usize = 4_096;
const MAX_DEPTH: usize = 128;
const MAX_BUILD_WORK: usize = 262_144;
const MAX_LIVE_EDGES: usize = 2_000_000;

type BuildResult<T> = Result<T, Pos>;

#[derive(Clone, Copy)]
pub enum Op<'a> {
    Simple(&'a Stmt),
    Eval(&'a Expr),
    Test(&'a Expr),
    // The third field is the lexical item slot for a simple loop binding.
    Iter(&'a Expr, Option<&'a Expr>, Option<usize>),
    Next,
    Cleanup,
    Nop,
    End,
}

pub struct Node<'a> {
    pub op: Op<'a>,
    /// Test: true/false; case Eval: match/miss; Next: body/exit.
    pub next: Vec<usize>,
    /// Deduplicated lexical reads in slot order.
    pub uses: Vec<usize>,
    pub pos: Pos,
}

pub struct Graph<'a> {
    pub nodes: Vec<Node<'a>>,
    pub entry: usize,
    pub cleanup_returns: HashSet<usize>,
    pub slots: Vec<(&'a str, Pos)>,
    scopes: Vec<Scope<'a>>,
    node_scopes: Vec<usize>,
    live: Live,
    writes: Vec<Vec<usize>>, // Indexed by slot.
}

#[derive(Default)]
struct Live {
    last: Vec<Vec<usize>>,
    // One bit per lexical binding and node; at most 4 MiB per graph.
    incoming: Vec<Vec<u64>>,
}
impl Graph<'_> {
    pub fn needed(&self, pc: usize, slot: usize) -> bool {
        self.live.incoming[pc][slot / 64] & (1 << (slot % 64)) != 0
    }
    /// Resolve a lexical binding, including declarations in their TDZ. Missing
    /// names (including free callees) are not value slots in this graph.
    pub fn slot(&self, pc: usize, name: &str) -> Option<usize> {
        lookup(&self.scopes, *self.node_scopes.get(pc)?, name)
    }

    /// Direct assignment, excluding the definition itself. Indirect writes
    /// through scalar loans must be accounted for separately by loan analysis.
    pub(super) fn assigned(&self, slot: usize) -> bool {
        self.writes[slot].iter().any(|&pc| {
            matches!(
                self.nodes[pc].op,
                Op::Simple(Stmt {
                    kind: Statement::Assign(..),
                    ..
                })
            )
        })
    }

    /// Explanations may exclude a read in a lazy arm or an entire edge after
    /// the forward fixed point. Never feed these refinements back into the
    /// projection that was used to establish those very facts.
    pub fn explained_reads(
        &self,
        observations: Vec<(Vec<usize>, Option<bool>)>,
    ) -> BuildResult<Vec<Vec<usize>>> {
        let nodes: Vec<_> = self
            .nodes
            .iter()
            .zip(observations)
            .map(|(node, (uses, chosen))| {
                let next = match chosen {
                    Some(t) => std::iter::once(node.next[usize::from(!t)])
                        .chain(node.next.iter().skip(2).copied())
                        .collect(),
                    None => node.next.clone(),
                };
                Node {
                    op: node.op,
                    next,
                    uses,
                    pos: node.pos,
                }
            })
            .collect();
        Ok(last_uses(&nodes, &self.writes)?.last)
    }

    /// Whether this node reads the current value and no successor needs it
    /// before it is overwritten. Merely writing a slot isn't a last use.
    pub fn last(&self, pc: usize, slot: usize) -> bool {
        self.live
            .last
            .get(pc)
            .is_some_and(|uses| uses.binary_search(&slot).is_ok())
    }
}

#[derive(Default)]
struct Scope<'a> {
    parent: Option<usize>,
    names: HashMap<&'a str, usize>,
}

fn lookup(scopes: &[Scope<'_>], mut scope: usize, name: &str) -> Option<usize> {
    loop {
        if let Some(&slot) = scopes[scope].names.get(name) {
            return Some(slot);
        }
        scope = scopes[scope].parent?;
    }
}

fn bindings(stmt: &Stmt) -> impl Iterator<Item = (&str, Pos)> {
    let single = match &stmt.kind {
        Statement::Define(p, ..) => Some((p.name.as_str(), p.pos)),
        _ => None,
    };
    let fields = match &stmt.kind {
        Statement::DefinePattern(p, ..) => p.bindings.as_slice(),
        _ => &[],
    };
    single
        .into_iter()
        .chain(fields.iter().map(|b| (b.name.as_str(), b.name_pos)))
}

#[derive(Clone, Copy)]
struct Targets {
    // Each jump bypasses the normal block exit. Track whether it also
    // leaves a scope that has already registered a deferred function.
    break_to: (usize, bool),
    continue_to: (usize, bool),
    cleanup_return: bool,
}
impl Targets {
    fn in_loop(self, exit: usize, advance: usize) -> Self {
        Self {
            break_to: (exit, false),
            continue_to: (advance, false),
            ..self
        }
    }
}

struct Builder<'a> {
    graph: Graph<'a>,
    work: usize,
}

/// Build from the executable body, with parameters already bound. Node IDs
/// are not execution order: traverse from `entry` using successor edges.
pub(super) fn build<'a>(params: &'a [Param], body: &'a [Stmt]) -> Result<Graph<'a>, Pos> {
    let mut b = Builder {
        graph: Graph {
            nodes: Vec::new(),
            entry: 0,
            cleanup_returns: HashSet::new(),
            slots: Vec::new(),
            scopes: vec![Scope::default()],
            node_scopes: Vec::new(),
            live: Live::default(),
            writes: Vec::new(),
        },
        work: MAX_BUILD_WORK,
    };
    for param in params {
        b.charge(1, param.pos)?;
        for (name, pos) in param.bound_names() {
            b.bind(0, name, pos)?;
        }
    }
    let scope = b.scope(0, body)?;
    let pos = body
        .last()
        .map(|s| s.pos)
        .unwrap_or(Pos { line: 1, col: 1 });
    let end = b.emit(scope, Op::End, pos, [])?;
    b.graph.entry = b.list(
        scope,
        body,
        end,
        Targets {
            break_to: (end, false),
            continue_to: (end, false),
            cleanup_return: false,
        },
        0,
    )?;
    b.graph.live = last_uses(&b.graph.nodes, &b.graph.writes)?;
    Ok(b.graph)
}

impl<'a> Builder<'a> {
    fn charge(&mut self, count: usize, pos: Pos) -> BuildResult<()> {
        self.work = self.work.checked_sub(count).ok_or(pos)?;
        Ok(())
    }

    fn bind(&mut self, scope: usize, name: &'a str, pos: Pos) -> BuildResult<()> {
        let slot = self.graph.slots.len();
        if slot == MAX_SLOTS {
            return Err(pos);
        }
        self.graph.scopes[scope].names.insert(name, slot);
        self.graph.slots.push((name, pos));
        self.graph.writes.push(Vec::new());
        Ok(())
    }

    fn scope(&mut self, parent: usize, body: &'a [Stmt]) -> BuildResult<usize> {
        let scope = self.graph.scopes.len();
        self.graph.scopes.push(Scope {
            parent: Some(parent),
            names: HashMap::new(),
        });
        // Reserve every declaration before looking at any initializer or read.
        for stmt in body {
            self.charge(1, stmt.pos)?;
            for (name, pos) in bindings(stmt) {
                self.bind(scope, name, pos)?;
            }
        }
        Ok(scope)
    }

    fn list(
        &mut self,
        scope: usize,
        body: &'a [Stmt],
        mut next: usize,
        targets: Targets,
        depth: usize,
    ) -> BuildResult<usize> {
        // A delayed function can change the heap on the way out. It has
        // no lexical reads here: explicit operands were captured earlier.
        let mut exits = targets;
        let first = body.iter().position(|s| matches!(&s.kind,
            Statement::Defer { on_error: false, call: Expr { kind: Expression::Call(n, _), .. } } if !matches!(n.as_str(), "#print" | "#parallelAll" | "#parallel")));
        if let Some(i) = first {
            next = self.emit(scope, Op::Cleanup, body[i].pos, [next])?;
            exits.break_to.1 = true;
            exits.continue_to.1 = true;
            exits.cleanup_return = true;
        }
        for (i, stmt) in body.iter().enumerate().rev() {
            if Some(i) == first {
                exits = targets;
            }
            next = self.stmt(scope, stmt, next, exits, depth)?;
        }
        Ok(next)
    }

    fn block(
        &mut self,
        parent: usize,
        body: &'a [Stmt],
        next: usize,
        targets: Targets,
        depth: usize,
    ) -> BuildResult<usize> {
        let scope = self.scope(parent, body)?;
        self.list(scope, body, next, targets, depth)
    }

    fn stmt(
        &mut self,
        scope: usize,
        stmt: &'a Stmt,
        next: usize,
        targets: Targets,
        depth: usize,
    ) -> BuildResult<usize> {
        use Statement::*;
        let pos = stmt.pos;
        if depth == MAX_DEPTH {
            return Err(pos);
        }
        let depth = depth + 1;
        match &stmt.kind {
            Function(..) | StructDecl(..) => Ok(next),
            Block(body) => self.block(scope, body, next, targets, depth),
            Throw(e) => self.emit(scope, Op::Eval(e), pos, []),
            Try(body, handler) => {
                let catch = self.block(scope, handler, next, targets, depth)?;
                let recovery = self.emit(scope, Op::Cleanup, pos, [catch])?;
                let first = self.graph.nodes.len();
                let entry = self.block(scope, body, next, targets, depth)?;
                // Any protected expression or cleanup can transfer to catch.
                self.charge(self.graph.nodes.len() - first, pos)?;
                for node in &mut self.graph.nodes[first..] {
                    node.next.push(recovery);
                }
                self.emit(scope, Op::Nop, pos, [entry, recovery])
            }
            If(test, yes, no) => {
                let yes = self.block(scope, yes, next, targets, depth)?;
                let no = self.block(scope, no, next, targets, depth)?;
                self.emit(scope, Op::Test(test), test.pos, [yes, no])
            }
            While(test, body) | DoWhile(test, body) => {
                let check = self.emit(scope, Op::Test(test), test.pos, [])?;
                let body = self.block(scope, body, check, targets.in_loop(next, check), depth)?;
                self.graph.nodes[check].next = vec![body, next];
                Ok(if matches!(stmt.kind, DoWhile(..)) {
                    body
                } else {
                    check
                })
            }
            For {
                init,
                test,
                step,
                body,
            } => {
                let init = init
                    .as_deref()
                    .map(std::slice::from_ref)
                    .unwrap_or_default();
                let header = self.scope(scope, init)?;
                let check = self.emit(header, Op::Test(test), test.pos, [])?;
                let step = match step {
                    Some(step) => self.stmt(header, step, check, targets, depth)?,
                    None => check,
                };
                let body = self.block(header, body, step, targets.in_loop(next, step), depth)?;
                self.graph.nodes[check].next = vec![body, next];
                self.list(header, init, check, targets, depth)
            }
            ForIn {
                source, end, body, ..
            } => {
                // Prove only cardinalities independent of later writes. A
                // literal array starts with a fixed iteration upper bound.
                let count = match (&source.kind, end.as_ref().map(|x| &x.kind)) {
                    (Expression::Array(items), None) => Some(items.len()),
                    (
                        Expression::Literal(super::Value::Int(start)),
                        Some(Expression::Literal(super::Value::Int(stop))),
                    ) => Some(stop.saturating_sub(*start).max(0) as usize),
                    _ => None,
                };
                let advance = if matches!(count, Some(0 | 1)) {
                    next
                } else {
                    self.emit(scope, Op::Next, source.pos, [])?
                };
                let body =
                    self.block(scope, body, advance, targets.in_loop(next, advance), depth)?;
                let first = match count {
                    Some(0) => next,
                    Some(1) => body,
                    _ => {
                        self.graph.nodes[advance].next = vec![body, next];
                        advance
                    }
                };
                let item = match self.graph.nodes[body].op {
                    Op::Simple(Stmt {
                        kind: Define(p, _, init),
                        ..
                    }) if matches!(&init.kind, Expression::Name(n) if n == "#item") => {
                        self.graph.slot(body, &p.name)
                    }
                    _ => None,
                };
                self.emit(
                    scope,
                    Op::Iter(source, end.as_ref(), item),
                    source.pos,
                    [first],
                )
            }
            Switch(value, arms) => {
                self.charge(arms.len(), pos)?;
                let targets = Targets {
                    break_to: (next, false),
                    ..targets
                };
                let mut entries = Vec::with_capacity(arms.len());
                let mut fallthrough = next;
                let mut dispatch = next;
                for arm in arms.iter().rev() {
                    fallthrough = self.block(scope, &arm.body, fallthrough, targets, depth)?;
                    entries.push(fallthrough);
                    if arm.test.is_none() {
                        dispatch = fallthrough;
                    }
                }
                for (arm, entry) in arms.iter().rev().zip(entries) {
                    if let Some(test) = &arm.test {
                        dispatch = match (&value.kind, &test.kind) {
                            (Expression::Literal(a), Expression::Literal(b)) => self.emit(
                                scope,
                                Op::Eval(test),
                                test.pos,
                                [if a.strict_eq(b) { entry } else { dispatch }],
                            )?,
                            _ => self.emit(scope, Op::Eval(test), test.pos, [entry, dispatch])?,
                        };
                    }
                }
                self.emit(scope, Op::Eval(value), value.pos, [dispatch])
            }
            Break | Continue => {
                let (to, cleanup) = if matches!(stmt.kind, Break) {
                    targets.break_to
                } else {
                    targets.continue_to
                };
                self.emit(
                    scope,
                    if cleanup { Op::Cleanup } else { Op::Nop },
                    pos,
                    [to],
                )
            }
            Return(_) => {
                let pc = self.emit(scope, Op::Simple(stmt), pos, [])?;
                if targets.cleanup_return {
                    self.graph.cleanup_returns.insert(pc);
                }
                Ok(pc)
            }
            Define(..)
            | DefinePattern(..)
            | Assign(..)
            | AssignIndex { .. }
            | AssignProperty { .. }
            | Evaluate(_)
            | Defer { .. }
            | Print(_) => self.emit(scope, Op::Simple(stmt), pos, [next]),
        }
    }

    fn emit(
        &mut self,
        scope: usize,
        op: Op<'a>,
        pos: Pos,
        next: impl Into<Vec<usize>>,
    ) -> BuildResult<usize> {
        let pc = self.graph.nodes.len();
        if pc == MAX_NODES {
            return Err(pos);
        }
        let mut uses = Vec::new();
        match op {
            Op::Simple(stmt) => {
                use Statement::*;
                let target = match &stmt.kind {
                    Assign(name, _) => Some(name.as_str()),
                    _ => None,
                };
                for name in bindings(stmt).map(|(name, _)| name).chain(target) {
                    if let Some(slot) = lookup(&self.graph.scopes, scope, name) {
                        self.graph.writes[slot].push(pc);
                    }
                }
                match &stmt.kind {
                    Define(_, _, e)
                    | DefinePattern(_, _, e)
                    | Assign(_, e)
                    | Return(e)
                    | Defer { call: e, .. }
                    | Evaluate(e) => self.read(scope, e, 0, &mut uses)?,
                    AssignIndex {
                        target, index, rhs, ..
                    } => {
                        for e in [target.as_ref(), index.as_ref(), rhs] {
                            self.read(scope, e, 0, &mut uses)?;
                        }
                    }
                    AssignProperty { target, rhs, .. } => {
                        self.read(scope, target, 0, &mut uses)?;
                        self.read(scope, rhs, 0, &mut uses)?;
                    }
                    Print(args) => {
                        for e in args {
                            self.read(scope, e, 0, &mut uses)?;
                        }
                    }
                    _ => unreachable!("non-simple statement"),
                }
            }
            Op::Eval(e) | Op::Test(e) => self.read(scope, e, 0, &mut uses)?,
            Op::Iter(source, end, _) => {
                self.read(scope, source, 0, &mut uses)?;
                if let Some(end) = end {
                    self.read(scope, end, 0, &mut uses)?;
                }
            }
            Op::Next | Op::Nop | Op::Cleanup | Op::End => {}
        }
        uses.sort_unstable();
        uses.dedup();
        self.graph.nodes.push(Node {
            op,
            next: next.into(),
            uses,
            pos,
        });
        self.graph.node_scopes.push(scope);
        Ok(pc)
    }

    fn read(
        &mut self,
        scope: usize,
        e: &Expr,
        depth: usize,
        uses: &mut Vec<usize>,
    ) -> BuildResult<()> {
        use Expression::*;
        if depth == MAX_DEPTH {
            return Err(e.pos);
        }
        self.charge(1, e.pos)?;
        let mut read = |e| self.read(scope, e, depth + 1, uses);
        match &e.kind {
            Literal(_) => {}
            Name(name) => uses.extend(lookup(&self.graph.scopes, scope, name)),
            Unary(_, a) | Property(a, _) => read(a)?,
            ShortCircuit(op @ ("&&" | "||"), a, b) => {
                read(a)?;
                if super::boolean(a) != Some(*op == "||") {
                    read(b)?;
                }
            }
            ShortCircuit(_, a, b) | Binary(_, a, b) | Index(a, b) => {
                read(a)?;
                read(b)?;
            }
            Choose(test, yes, no) => {
                read(test)?;
                if super::boolean(test) != Some(false) {
                    read(yes)?;
                }
                if super::boolean(test) != Some(true) {
                    read(no)?;
                }
            }
            Array(items) | Template(items) | Spread(_, items) => {
                for e in items {
                    read(e)?;
                }
            }
            Record(_, fields) => {
                for field in fields {
                    read(&field.value)?;
                }
            }
            // A bare callee isn't loaded as a value; methods have their
            // receiver as the first argument.
            Call(_, args) | MethodCall { args, .. } | Arithmetic(_, args) => {
                for e in &args.values {
                    read(e)?;
                }
            }
        }
        Ok(())
    }
}

fn last_uses(nodes: &[Node<'_>], writes: &[Vec<usize>]) -> BuildResult<Live> {
    let mut preds = vec![Vec::new(); nodes.len()];
    let mut readers = vec![Vec::new(); writes.len()];
    for (pc, node) in nodes.iter().enumerate() {
        for &succ in &node.next {
            preds[succ].push(pc);
        }
        for &slot in &node.uses {
            readers[slot].push(pc);
        }
    }

    let mut last = vec![Vec::new(); nodes.len()];
    let mut incoming = vec![vec![0u64; writes.len().div_ceil(64)]; nodes.len()];
    let mut live = vec![0; nodes.len()];
    let mut killed = vec![0; nodes.len()];
    let mut queue = Vec::new();
    let mut budget = MAX_LIVE_EDGES;
    for (slot, reads) in readers.iter().enumerate() {
        if reads.is_empty() {
            continue;
        }
        // One backward fixed point per slot: a read seeds live-in, even if
        // it also writes. Other writes stop propagation of the old value.
        let stamp = slot + 1;
        for &pc in &writes[slot] {
            killed[pc] = stamp;
        }
        for &pc in reads {
            live[pc] = stamp;
        }
        queue.extend_from_slice(reads);
        while let Some(pc) = queue.pop() {
            incoming[pc][slot / 64] |= 1 << (slot % 64);
            budget = budget.checked_sub(preds[pc].len()).ok_or(nodes[pc].pos)?;
            for &pred in &preds[pc] {
                if live[pred] != stamp && killed[pred] != stamp {
                    live[pred] = stamp;
                    queue.push(pred);
                }
            }
        }
        for &pc in reads {
            if killed[pc] == stamp || nodes[pc].next.iter().all(|&succ| live[succ] != stamp) {
                last[pc].push(slot);
            }
        }
    }
    Ok(Live { last, incoming })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse;

    fn at(g: &Graph<'_>, line: usize) -> usize {
        g.nodes
            .iter()
            .position(|n| n.pos.line == line && !matches!(n.op, Op::End))
            .unwrap()
    }

    #[test]
    fn branches_join_and_keep_literal_edges() {
        let p =
            parse("let x = 0;\nif true {\n print(x, x);\n} else {\n x = 1;\n}\nprint(x);").unwrap();
        let g = build(&[], &p.body).unwrap();
        let [test, yes, no, join] = [2, 3, 5, 7].map(|line| at(&g, line));
        let x = g.slot(test, "x").unwrap();
        assert_eq!(g.entry, at(&g, 1));
        assert!(matches!(g.nodes[test].op, Op::Test(_)));
        assert_eq!(g.nodes[test].next, [yes, no]);
        assert_eq!(g.nodes[yes].next, [join]);
        assert_eq!(g.nodes[no].next, [join]);
        assert_eq!(g.nodes[yes].uses, [x]);
        assert!(!g.last(yes, x));
        assert!(!g.last(no, x));
        assert!(g.last(join, x));
        let end = &g.nodes[g.nodes[join].next[0]];
        assert!(matches!(end.op, Op::End) && end.next.is_empty());
    }

    #[test]
    fn for_header_scope_and_do_while_continue() {
        let p = parse(
            "let i = 0;
             for (let i = 0; i < 2; i++) {
                 print(i);
                 continue;
             }
             do {
                 print(i);
                 continue;
             } while (i < 2);
             print(i);",
        )
        .unwrap();
        let g = build(&[], &p.body).unwrap();
        let [inside, go_step, do_body, go_check, do_check, after] =
            [3, 4, 7, 8, 9, 10].map(|line| at(&g, line));
        let init = g.nodes[g.entry].next[0];
        let check = g.nodes[init].next[0];
        let step = g.nodes[go_step].next[0];
        let inner = g.slot(check, "i").unwrap();
        let outer = g.slot(do_body, "i").unwrap();
        assert_ne!(inner, outer);
        assert_eq!(g.slot(step, "i"), Some(inner));
        assert_eq!(g.nodes[check].next, [inside, do_body]);
        assert_eq!(g.nodes[step].next, [check]);
        assert_eq!(g.nodes[go_check].next, [do_check]);
        assert_eq!(g.nodes[do_check].next, [do_body, after]);
        assert!(!g.last(inside, inner));
        assert!(g.last(step, inner)); // increment reads and replaces the old i
        assert!(!g.last(do_body, outer));
        assert!(g.last(after, outer));
    }

    #[test]
    fn iteration_source_is_read_once_and_bindings_are_local() {
        let p = parse("let lo = 0; let hi = 2;\nfor n, i in lo..hi {\n print(n, i);\n continue;\n}\nprint(0);")
            .unwrap();
        let g = build(&[], &p.body).unwrap();
        let iter = g.nodes[g.nodes[g.entry].next[0]].next[0];
        assert!(matches!(g.nodes[iter].op, Op::Iter(_, Some(_), Some(_))));
        let advance = g.nodes[iter].next[0];
        assert!(matches!(g.nodes[advance].op, Op::Next));
        let [item, exit] = g.nodes[advance].next[..] else {
            panic!("advance edges")
        };
        assert!(g.nodes[item].uses.is_empty());
        assert_eq!(exit, at(&g, 6));
        assert_eq!(g.nodes[at(&g, 4)].next, [advance]);
        assert!(g.slot(item, "#item").is_none());
        assert!(g.slot(exit, "n").is_none());
        assert!(g.last(iter, g.slot(iter, "lo").unwrap()));
        assert!(g.last(iter, g.slot(iter, "hi").unwrap()));
    }

    #[test]
    fn switch_dispatch_fallthrough_and_nested_control() {
        let p = parse(
            "let x = 0;
             while (true) {
                 switch (x) {
                     case 1:
                         print(x);
                     default:
                         print(x);
                     case 2:
                         switch (x) {
                             case 3:
                                 break;
                             default:
                                 continue;
                         }
                         break;
                 }
                 break;
             }
             print(x);",
        )
        .unwrap();
        let g = build(&[], &p.body).unwrap();
        let [
            check,
            value,
            case1,
            arm1,
            fallback,
            case2,
            nested,
            case3,
            inner_break,
            go_check,
            outer_break,
            loop_break,
            exit,
        ] = [2, 3, 4, 5, 7, 8, 9, 10, 11, 13, 15, 17, 19].map(|line| at(&g, line));
        for pc in [value, case1, case2, nested, case3] {
            assert!(matches!(g.nodes[pc].op, Op::Eval(_)));
        }
        for (pc, edges) in [
            (check, &[value, exit][..]),
            (value, &[case1]),
            (case1, &[arm1, case2]),
            (case2, &[nested, fallback]),
            (arm1, &[fallback]),
            (fallback, &[nested]),
            (nested, &[case3]),
            (case3, &[inner_break, go_check]),
            (inner_break, &[outer_break]),
            (outer_break, &[loop_break]),
            (go_check, &[check]),
            (loop_break, &[exit]),
        ] {
            assert_eq!(g.nodes[pc].next, edges);
        }
    }

    #[test]
    fn tdz_shadows_parameters_and_functions_have_no_global_slots() {
        let p = parse(
            "struct R {} fn helper(p) => p;
             let global = 0;
             fn f([x, y], z) {
                 { print(x); let x = z; }
                 return helper(x ? y : z) + global;
             }",
        )
        .unwrap();
        let top = build(&[], &p.body).unwrap();
        assert_eq!(top.nodes.len(), 2);
        assert_eq!(top.slots.len(), 1);
        let Statement::Function(_, params, _, body) = &p.body[3].kind else {
            panic!("function")
        };
        let g = build(params, body).unwrap();
        let ret = at(&g, 5);
        assert_eq!(
            g.slots.iter().map(|s| s.0).collect::<Vec<_>>(),
            ["x", "y", "z", "x"]
        );
        assert_eq!(g.slot(g.entry, "x"), Some(3));
        assert_eq!(g.nodes[g.entry].uses, [3]);
        assert_eq!(g.slot(ret, "x"), Some(0));
        for name in ["helper", "R", "global"] {
            assert!(g.slot(ret, name).is_none());
        }
        assert_eq!(g.nodes[ret].uses, [0, 1, 2]);
    }

    #[test]
    fn overwrite_and_unreachable_reads_do_not_keep_old_values_live() {
        let p = parse(
            "fn f(x, y) {
                 print(x);
                 x = 0;
                 print(x);
                 return y;
                 print(x, y);
             }",
        )
        .unwrap();
        let Statement::Function(_, params, _, body) = &p.body[0].kind else {
            panic!("function")
        };
        let g = build(params, body).unwrap();
        let [before, write, after, ret, dead] = [2, 3, 4, 5, 6].map(|line| at(&g, line));
        assert!(g.last(before, 0));
        assert!(g.nodes[write].uses.is_empty());
        assert!(!g.last(write, 0));
        assert!(g.last(after, 0));
        assert!(g.last(ret, 1));
        assert!(g.nodes[ret].next.is_empty());
        assert!(g.nodes.iter().all(|n| !n.next.contains(&dead)));
    }

    #[test]
    fn back_edges_preserve_reads_but_mutations_do_not_kill_bindings() {
        let p = parse(
            "let x = [0];
             while (true) {
                 print(x);
             }
             x[0] = 1;
             x.field = x;
             print(x);",
        )
        .unwrap();
        let g = build(&[], &p.body).unwrap();
        let [body, index, property, exit] = [3, 5, 6, 7].map(|line| at(&g, line));
        let x = g.slot(body, "x").unwrap();
        for pc in [body, index, property] {
            assert_eq!(g.nodes[pc].uses, [x]);
            assert!(!g.last(pc, x));
        }
        assert!(g.last(exit, x));

        let p = parse("let x = 0;\nwhile (true) {\n print(x);\n}").unwrap();
        let g = build(&[], &p.body).unwrap();
        assert!(!g.last(at(&g, 3), 0)); // the back edge is the only future use
    }

    #[test]
    fn complexity_limits_return_a_position() {
        let p = parse(&"print(0);\n".repeat(MAX_NODES)).unwrap();
        assert_eq!(build(&[], &p.body).err(), Some(p.body[0].pos));
        let p = parse(
            &(0..=MAX_SLOTS)
                .map(|i| format!("let x{i} = 0;\n"))
                .collect::<String>(),
        )
        .unwrap();
        assert_eq!(
            build(&[], &p.body).err(),
            bindings(&p.body[MAX_SLOTS]).next().map(|(_, pos)| pos)
        );

        let pos = Pos { line: 1, col: 1 };
        let mut nodes: Vec<_> = (0..4096)
            .map(|pc| Node {
                op: Op::Nop,
                next: vec![pc + 1],
                uses: vec![],
                pos,
            })
            .collect();
        nodes.push(Node {
            op: Op::End,
            next: vec![],
            uses: (0..512).collect(),
            pos,
        });
        assert_eq!(last_uses(&nodes, &vec![vec![]; 512]).err(), Some(pos));
    }
}
