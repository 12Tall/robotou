//! Mandatory check for non-escaping, lexical slot, element, range and field loans.
//! A loan never becomes a JX value. After validation we address the original
//! slot, array plus a captured index, or named struct binding plus a field.
//! Nothing here makes an Rc, a native address or an ordinary alias thread-safe.
mod field;
mod lower;
mod proof;
mod visit;
use super::{Graph, Op, cfg, limit};
use crate::lexer::{Pos, Result};
use crate::syntax::{CallArgs, Expr, Expression as E, Param, RecordKind, Statement as S, Stmt};
use crate::value::{Type, Value};
use proof::{Interval, Proofs};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Copy, PartialEq)]
enum Storage {
    Scalar,
    Array,
    Unknown,
}
impl Storage {
    fn typed(ty: &Type) -> Self {
        match ty {
            Type::I32 | Type::I64 | Type::U64 | Type::Bool | Type::String | Type::Number => {
                Self::Scalar
            }
            Type::Array(t, _) | Type::DynArray(t) if **t == Type::I32 => Self::Array,
            _ => Self::Unknown,
        }
    }
}
struct Binding {
    mutable: bool,
    storage: Storage,
    root: usize,
    record: Record,
}

#[derive(Clone, Copy, Default)]
struct Record {
    layout: Option<usize>,
    // An unchanged, named binding, and whether its initializer allocates.
    identity: Option<(usize, bool)>,
}
#[derive(Clone)]
struct Span {
    end: String,
}

#[derive(Clone)]
struct Loan {
    slot: usize,
    owner: usize,
    name: String,
    pos: Pos,
    index: Option<String>,
    interval: Interval,
    span: Option<Span>,
    proven_admission: bool,
    field: Option<String>,
    check_scalar: bool,
    write: bool,
}
impl Loan {
    fn subscript(&self, index: Expr, pos: Pos, proven: bool) -> Expr {
        let start = name(self.index.as_ref().unwrap(), pos);
        match &self.span {
            Some(_) if proven && self.interval.starts_at_zero() => index,
            Some(_) if proven && constant(&index) == Some(0) => start,
            Some(_) if proven => Expr {
                pos,
                kind: E::Binary("#loan_add", Box::new(start), Box::new(index)),
            },
            Some(span) => intrinsic(
                "#loan_offset",
                vec![start, name(&span.end, pos), index],
                pos,
            ),
            None => start,
        }
    }
    fn reference(&self, pos: Pos, index: Option<Expr>, proven: bool) -> Expr {
        let target = name(&self.name, pos);
        if let Some(field) = &self.field {
            return Expr {
                pos,
                kind: E::Property(Box::new(target), field.clone()),
            };
        }
        if self.index.is_some() {
            Expr {
                pos,
                kind: E::Index(
                    Box::new(target),
                    Box::new(self.subscript(index.unwrap(), pos, proven)),
                ),
            }
        } else {
            target
        }
    }
    fn scalar(&self, value: Expr) -> Expr {
        if self.check_scalar {
            let pos = value.pos;
            intrinsic("#loan_scalar", vec![value], pos)
        } else {
            value
        }
    }
    fn message(&self, op: &str) -> String {
        let mode = if self.write {
            "exclusive write"
        } else {
            "shared read"
        };
        let place = match &self.field {
            Some(field) => format!("{}.{field}", self.name),
            None => self.name.clone(),
        };
        format!(
            "borrow conflict: {op} conflicts with {mode} borrow of '{place}' at {}",
            self.pos
        )
    }
}
fn name(s: &str, pos: Pos) -> Expr {
    Expr {
        pos,
        kind: E::Name(s.into()),
    }
}
fn intrinsic(function: &str, values: Vec<Expr>, pos: Pos) -> Expr {
    Expr {
        pos,
        kind: E::Call(
            function.into(),
            Box::new(CallArgs {
                spreads: Vec::new(),
                values,
                named: vec![],
            }),
        ),
    }
}
fn raw(target: &Expr) -> Option<(&str, Pos)> {
    if let E::Unary("#raw", inner) = &target.kind
        && let E::Name(n) = &inner.kind
    {
        Some((n, inner.pos))
    } else {
        None
    }
}
fn constant(e: &Expr) -> Option<i32> {
    if let E::Literal(Value::Int(i)) = e.kind {
        Some(i)
    } else {
        None
    }
}
fn earlier(a: Pos, b: Pos) -> bool {
    (a.line, a.col) < (b.line, b.col)
}
struct Guard {
    pos: Pos,
    first: String,
    kind: GuardKind,
    message: String,
}
enum GuardKind {
    Element {
        saved: String,
        old_end: Option<String>,
        other: String,
        new_start: Option<String>,
    },
    Resize,
    Field,
}
struct AccessSite {
    loan: Loan,
    in_bounds: bool,
}
#[derive(Default)]
struct Edits {
    declarations: HashMap<Pos, Loan>,
    accesses: HashMap<Pos, AccessSite>,
    guards: HashMap<Pos, Vec<Guard>>,
    scalars: HashSet<Pos>,
    builtin_only: HashSet<Pos>,
}
struct Plan<'a, 'g> {
    graph: &'g Graph<'a>,
    layouts: field::Layouts<'g>,
    fresh_arrays: HashSet<usize>,
    bindings: HashMap<usize, Binding>,
    loans: BTreeMap<usize, Loan>,
    proofs: Proofs,
    module_slots: usize,
    edits: Edits,
    budget: usize,
}

pub(crate) fn lower(
    params: &[Param],
    body: &mut Vec<Stmt>,
    module: bool,
    structs: &super::functions::Structs,
) -> Result<()> {
    let edits = {
        let graph = cfg::build(params, body).map_err(limit)?;
        let module_slots = if module {
            body.iter()
                .filter(|s| matches!(s.kind, S::Define(..) | S::DefinePattern(..)))
                .map(|s| s.kind.declared_names().count())
                .sum()
        } else {
            0
        };
        let mut plan = Plan {
            graph: &graph,
            layouts: field::Layouts::new(structs, &graph),
            fresh_arrays: HashSet::new(),
            bindings: HashMap::new(),
            loans: BTreeMap::new(),
            proofs: Proofs::default(),
            module_slots,
            edits: Edits::default(),
            budget: 2_000_000,
        };
        plan.index(params)?;
        plan.check()?;
        plan.edits
    };
    lower::apply(body, edits)
}
impl Plan<'_, '_> {
    fn index(&mut self, params: &[Param]) -> Result<()> {
        let graph = self.graph;
        let layouts = &self.layouts;
        let mut lengths = HashMap::new();
        let mut slot = 0;
        for p in params {
            if p.pattern.is_none() {
                if let Type::Array(_, n) = p.ty {
                    lengths.insert(slot, n);
                } else if p.ty == Type::I32 {
                    self.proofs.integers.insert(slot);
                }
                self.bindings.insert(
                    slot,
                    Binding {
                        mutable: true,
                        storage: Storage::typed(&p.ty),
                        root: slot,
                        record: layouts.annotation(&p.ty, slot),
                    },
                );
            }
            slot += p.bound_names().count();
        }
        // Slots, not names, distinguish shadowed definitions. A const alias
        // of another immutable array preserves that allocation identity.
        let mut defs = vec![];
        for (pc, node) in graph.nodes.iter().enumerate() {
            if let Op::Simple(Stmt {
                kind: S::Define(p, mutable, init),
                ..
            }) = node.op
            {
                let slot = graph.slot(pc, &p.name).ok_or_else(|| limit(p.pos))?;
                // Erasing a declaration must never hide a duplicate binding.
                if graph.slots[slot].1 != p.pos {
                    return Err(p.pos.error(format!("duplicate declaration '{}'", p.name)));
                }
                self.bindings.insert(
                    slot,
                    Binding {
                        mutable: *mutable,
                        storage: Storage::typed(&p.ty),
                        root: slot,
                        record: layouts.annotation(&p.ty, slot),
                    },
                );
                if let Type::Array(_, n) = p.ty {
                    lengths.insert(slot, n);
                } else if p.ty == Type::I32 {
                    self.proofs.integers.insert(slot);
                }
                // Only immutable roots allocated by distinct literals are
                // disjoint. Unrelated parameter names are never evidence.
                if !mutable && matches!(init.kind, E::Array(_)) {
                    self.fresh_arrays.insert(slot);
                }
                defs.push((pc, slot, p, init));
            }
        }
        defs.sort_by_key(|(_, _, p, _)| (p.pos.line, p.pos.col));
        for &(pc, slot, p, init) in &defs {
            let record = self.record_initializer(pc, slot, p, init);
            self.bindings.get_mut(&slot).unwrap().record = record;
            if let E::Name(n) = &init.kind
                && let Some(other) = graph.slot(pc, n)
                && let Some(b) = self.bindings.get(&other)
                && !b.mutable
                && !self.bindings[&slot].mutable
                && b.storage == Storage::Array
            {
                let root = b.root;
                self.bindings.insert(
                    slot,
                    Binding {
                        mutable: false,
                        storage: Storage::Array,
                        root,
                        record: Record::default(),
                    },
                );
            } else if matches!(
                init.kind,
                E::Literal(
                    Value::Int(_)
                        | Value::Long(_)
                        | Value::Bool(_)
                        | Value::Number(_)
                        | Value::Text(_)
                )
            ) && !self.bindings[&slot].mutable
                && p.ty == Type::Dynamic
            {
                self.bindings.get_mut(&slot).unwrap().storage = Storage::Scalar;
            }
        }
        let mut indices = Vec::new();
        for &(pc, slot, p, init) in &defs {
            let E::Unary("&", target) = &init.kind else {
                continue;
            };
            let pos = init.pos;
            if slot < self.module_slots {
                return Err(
                    pos.error("a scoped borrow must be local; use a block { ... } or function")
                );
            }
            if p.ty != Type::Dynamic {
                return Err(pos.error("a scoped borrow requires an inferred binding"));
            }
            let (base, idx, field) = match &target.kind {
                E::Index(a, i) => (a.as_ref(), Some(i.as_ref()), None),
                E::Property(a, field) => (a.as_ref(), None, Some(field)),
                _ => (target.as_ref(), None, None),
            };
            let E::Name(n) = &base.kind else {
                return Err(pos.error("expected &variable, &array[index] or &struct.field"));
            };
            let owner = graph
                .slot(pc, n)
                .ok_or_else(|| pos.error("borrow target must be a local binding"))?;
            if !earlier(graph.slots[owner].1, p.pos) || self.loans.contains_key(&owner) {
                return Err(
                    pos.error("borrow target must be initialized and cannot itself be a borrow")
                );
            }
            let Some(b) = self.bindings.get(&owner) else {
                return Err(pos.error("unsupported borrow target"));
            };
            if idx.is_some() && b.storage != Storage::Array {
                return Err(pos.error("element borrow requires an i32[] or [i32; N] binding"));
            }
            if let Some(field) = field {
                if !layouts.has_field(b.record.layout, field) {
                    return Err(
                        pos.error("field borrow requires an i32 field of a named struct binding")
                    );
                }
            } else if idx.is_none() && b.storage == Storage::Array {
                return Err(pos.error("borrow one array element with &array[index]"));
            }
            if let Some(index) = idx {
                indices.push((pc, slot, index));
            }
            let span = idx
                .filter(|e| matches!(e.kind, E::Binary("#range", ..)))
                .map(|_| Span {
                    end: format!("#loan:end:{slot}"),
                });
            self.loans.insert(
                slot,
                Loan {
                    slot,
                    owner,
                    name: n.clone(),
                    pos,
                    index: idx.map(|_| format!("#loan:{slot}")),
                    interval: Interval::default(),
                    span,
                    proven_admission: false,
                    field: field.cloned(),
                    check_scalar: field.is_none() && b.storage == Storage::Unknown,
                    write: false,
                },
            );
        }
        // Infer exclusivity from actual write syntax, never from whether
        // the pointer binding was declared with `let` rather than `const`.
        for (pc, node) in graph.nodes.iter().enumerate() {
            if let Op::Simple(Stmt {
                kind: S::AssignIndex { target, .. },
                ..
            }) = node.op
                && let Some((n, pos)) = raw(target)
            {
                let slot = graph
                    .slot(pc, n)
                    .ok_or_else(|| pos.error("raw access requires a scoped borrow"))?;
                let loan = self
                    .loans
                    .get_mut(&slot)
                    .ok_or_else(|| pos.error("raw access requires a scoped borrow"))?;
                if loan.index.is_none()
                    && loan.field.is_none()
                    && !self.bindings[&loan.owner].mutable
                {
                    return Err(pos.error(format!(
                        "cannot write through read-only borrow of '{}' at {}",
                        loan.name, loan.pos
                    )));
                }
                loan.write = true;
            }
        }
        if !indices.is_empty() {
            self.prove_bounds(&lengths, indices);
        }
        Ok(())
    }
    fn check(&mut self) -> Result<()> {
        let graph = self.graph;
        let mut order: Vec<_> = (0..graph.nodes.len()).collect();
        order.sort_by_key(|&pc| {
            let p = graph.nodes[pc].pos;
            (p.line, p.col)
        });
        for pc in order {
            let node = &graph.nodes[pc];
            self.budget = self
                .budget
                .checked_sub(self.loans.len() + 1)
                .ok_or_else(|| limit(node.pos))?;
            let active: Vec<_> = self
                .loans
                .values()
                .filter(|l| graph.needed(pc, l.slot))
                .collect();
            let mut visit = Visit {
                plan: self,
                pc,
                active,
                guards: vec![],
                scalars: vec![],
                builtin_only: vec![],
                accesses: vec![],
                remaining: self.budget,
            };
            let mut declaration = false;
            match node.op {
                Op::Simple(stmt) => declaration = visit.statement(stmt)?,
                Op::Eval(e) | Op::Test(e) => visit.expr(e)?,
                Op::Iter(a, b, _) => {
                    visit.expr(a)?;
                    if let Some(end) = b {
                        visit.expr(end)?;
                    }
                }
                Op::Cleanup => visit.barrier(node.pos)?,
                Op::Next | Op::Nop | Op::End => {}
            }
            let Visit {
                guards,
                scalars,
                builtin_only,
                accesses,
                remaining,
                ..
            } = visit;
            self.budget = remaining;
            self.edits.accesses.extend(accesses);
            self.edits.scalars.extend(scalars);
            self.edits.builtin_only.extend(builtin_only);
            if declaration
                && let Op::Simple(Stmt {
                    kind: S::Define(p, _, init),
                    ..
                }) = node.op
            {
                let slot = graph.slot(pc, &p.name).unwrap();
                self.edits
                    .declarations
                    .insert(init.pos, self.loans[&slot].clone());
            }
            // Bound total added depth, including nested subscripts.
            if guards.len() > 16 {
                return Err(limit(node.pos));
            }
            for (at, guard) in guards {
                self.edits.guards.entry(at).or_default().push(guard);
            }
        }
        Ok(())
    }
}

struct Visit<'p, 'a, 'g> {
    plan: &'p Plan<'a, 'g>,
    pc: usize,
    active: Vec<&'p Loan>,
    guards: Vec<(Pos, Guard)>,
    scalars: Vec<Pos>,
    builtin_only: Vec<Pos>,
    accesses: Vec<(Pos, AccessSite)>,
    remaining: usize,
}
