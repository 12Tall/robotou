//! Local proofs only. Never replace the evaluation of an endpoint, arithmetic
//! operation or subscript. Facts below hold *after* those operations succeed.
use super::*;

// Either a literal, or the value of one stable i32 slot plus a literal.
// Widen before forming the exclusive end of a point, even for i32::MAX.
#[derive(Clone, Copy)]
struct Term {
    base: Option<usize>,
    delta: i64,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Interval {
    start: Option<Term>,
    end: Option<Term>,
}
impl Interval {
    fn point(start: Option<Term>) -> Self {
        Self {
            start,
            end: start.map(|t| Term {
                delta: t.delta + 1,
                ..t
            }),
        }
    }
    pub(super) fn fixed(self) -> Option<(i64, i64)> {
        let (a, b) = (self.start?, self.end?);
        (a.base.is_none() && b.base.is_none()).then_some((a.delta, b.delta))
    }
    pub(super) fn width(self) -> Option<i32> {
        let (a, b) = (self.start?, self.end?);
        if a.base != b.base || a.delta > b.delta {
            return None;
        }
        i32::try_from(b.delta - a.delta).ok()
    }
    pub(super) fn starts_at_zero(self) -> bool {
        matches!(
            self.start,
            Some(Term {
                base: None,
                delta: 0
            })
        )
    }
    pub(super) fn disjoint(self, other: Self) -> bool {
        let before = |a: Self, b: Self| matches!((a.end, b.start), (Some(x), Some(y)) if x.base == y.base && x.delta <= y.delta);
        before(self, other) || before(other, self) || before(self, self) || before(other, other)
    }
}

// Every recorded index is an i32 in [0, limit). A length identified by a
// loan slot cannot be transferred to a different, merely similar-looking loan.
#[derive(Clone, Copy)]
enum Limit {
    Fixed(i32),
    Length(usize),
}

#[derive(Default)]
pub(super) struct Proofs {
    pub(super) integers: HashSet<usize>,
    indices: HashMap<usize, Limit>,
}

impl Plan<'_, '_> {
    fn term(&self, pc: usize, e: &Expr) -> Option<Term> {
        if let Some(i) = constant(e) {
            return Some(Term {
                base: None,
                delta: i.into(),
            });
        }
        let e = match &e.kind {
            E::Unary("#loan_i32", arg) => arg,
            _ => e,
        };
        let (base, delta) = match &e.kind {
            E::Arithmetic(op @ ("+" | "-"), _) => {
                let (a, b) = e.kind.operands();
                let offset = i64::from(constant(b)?);
                (a, if *op == "+" { offset } else { -offset })
            }
            _ => (e, 0),
        };
        let E::Name(n) = &base.kind else { return None };
        let slot = self.graph.slot(pc, n)?;
        self.proofs.integers.contains(&slot).then_some(Term {
            base: Some(slot),
            delta,
        })
    }
    pub(super) fn known_point(&self, pc: usize, e: &Expr) -> Option<Interval> {
        Some(Interval::point(Some(self.term(pc, e)?)))
    }
    fn interval(&self, pc: usize, e: &Expr) -> Interval {
        match &e.kind {
            E::Binary("#range", lo, hi) => Interval {
                start: self.term(pc, lo),
                end: self.term(pc, hi),
            },
            _ => Interval::point(self.term(pc, e)),
        }
    }
    fn limit(&self, pc: usize, e: &Expr) -> Option<Limit> {
        if let Some(n) = constant(e) {
            return (n >= 0).then_some(Limit::Fixed(n));
        }
        let E::Property(base, field) = &e.kind else {
            return None;
        };
        let E::Name(n) = &base.kind else { return None };
        let l = self.loans.get(&self.graph.slot(pc, n)?)?;
        if field != "length" || l.span.is_none() {
            return None;
        }
        Some(
            l.interval
                .width()
                .map_or(Limit::Length(l.slot), Limit::Fixed),
        )
    }
    fn index_limit(&self, pc: usize, e: &Expr) -> Option<Limit> {
        match &e.kind {
            E::Name(n) => self.proofs.indices.get(&self.graph.slot(pc, n)?).copied(),
            // (i + k) % length is nonnegative only for nonnegative inputs.
            // Keep the original checked addition and remainder (including % 0).
            E::Arithmetic("%", _) => {
                let (lhs, rhs) = e.kind.operands();
                let base = match &lhs.kind {
                    E::Arithmetic("+", args) if constant(&args.values[1])? >= 0 => &args.values[0],
                    _ => lhs,
                };
                let E::Name(n) = &base.kind else { return None };
                self.proofs.indices.get(&self.graph.slot(pc, n)?)?;
                self.limit(pc, rhs)
            }
            _ => None,
        }
    }
    pub(super) fn in_bounds(&self, pc: usize, l: &Loan, e: &Expr) -> bool {
        if let Some(i) = constant(e) {
            return i >= 0 && l.interval.width().is_some_and(|len| i < len);
        }
        match self.index_limit(pc, e) {
            Some(Limit::Fixed(end)) => l.interval.width().is_some_and(|len| end <= len),
            Some(Limit::Length(slot)) => slot == l.slot,
            None => false,
        }
    }
    pub(super) fn prove_bounds(
        &mut self,
        lengths: &HashMap<usize, usize>,
        indices: Vec<(usize, usize, &Expr)>,
    ) {
        let graph = self.graph;
        // An assignment anywhere (even via a helper-expanded scalar write)
        // invalidates the slot for the whole body. Calls may change globals.
        let indirect: HashSet<_> = self
            .loans
            .values()
            .filter(|l| l.write && l.index.is_none() && l.field.is_none())
            .map(|l| l.owner)
            .collect();
        let stable = |slot: usize| {
            !indirect.contains(&slot)
                && !graph.assigned(slot)
                && (slot >= self.module_slots || !self.bindings[&slot].mutable)
        };
        self.proofs.integers.retain(|&slot| stable(slot));
        for (pc, slot, index) in indices {
            let interval = self.interval(pc, index);
            let l = self.loans.get_mut(&slot).unwrap();
            l.interval = interval;
            let root = self.bindings[&l.owner].root;
            l.proven_admission = interval.fixed().is_some_and(|(lo, hi)| {
                0 <= lo && lo <= hi && lengths.get(&root).is_some_and(|&n| hi as usize <= n)
            });
        }
        for (pc, node) in graph.nodes.iter().enumerate() {
            if let Op::Iter(start, Some(end), Some(slot)) = node.op
                && stable(slot)
                && constant(start).is_some_and(|i| i >= 0)
                && let Some(limit) = self.limit(pc, end)
            {
                self.proofs.indices.insert(slot, limit);
            }
        }
        // One hop from a loop counter. Do not iterate to a fixed point or
        // let the order in which the CFG was built affect the result.
        let mut derived = vec![];
        for (pc, node) in graph.nodes.iter().enumerate() {
            if let Op::Simple(Stmt {
                kind: S::Define(p, _, init),
                ..
            }) = node.op
                && matches!(p.ty, Type::Dynamic | Type::I32)
                && let Some(limit) = self.index_limit(pc, init)
                && let Some(slot) = graph.slot(pc, &p.name)
                && stable(slot)
            {
                derived.push((slot, limit));
            }
        }
        self.proofs.indices.extend(derived);
        // Successful range iteration and the recognized index expressions
        // always yield integers, never an aggregate requiring a traversal guard.
        for slot in self.proofs.indices.keys() {
            self.bindings.get_mut(slot).unwrap().storage = Storage::Scalar;
        }
    }
}
