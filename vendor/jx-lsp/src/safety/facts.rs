use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(super) enum Id {
    Arg(usize),
    // Each abstract evaluation, including a second invocation of the same
    // factory, gets its own identity. At joins only equal identities survive.
    Allocation(usize),
    // A single observed reference, selected from several known allocations.
    // Separate evaluations of the same unknown index are not identical.
    Selection(usize),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Array,
    Record,
    Class(routes::Class),
    Parameter,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Origin {
    pub id: Id,
    pub module: usize,
    pub pos: Pos,
    pub kind: Kind,
}
pub(super) type Fact = Option<Origin>;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Known {
    Ref(Origin),
    Index(usize),
    Bool(bool),
}
impl Known {
    pub fn index(self) -> Option<Part> {
        match self {
            Self::Index(i) => Some(Part::Index(i)),
            _ => None,
        }
    }
    pub fn reference(self) -> Fact {
        if let Self::Ref(o) = self {
            Some(o)
        } else {
            None
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Part {
    Index(usize),
    Field(Rc<str>),
}
#[derive(Default, Clone)]
pub(super) struct State {
    pub vars: BTreeMap<usize, Known>,
    pub globals: BTreeMap<usize, Known>,
    pub cursors: BTreeMap<usize, Origin>,
    pub item: Fact,
    pub fields: BTreeMap<(Id, Part), Known>,
    pub lengths: BTreeMap<Id, usize>,
    // Extra roots: a summary keeps parameter contents after their last use,
    // because the caller can still reach them. Empty in ordinary analysis.
    pub roots: BTreeSet<Id>,
}
impl State {
    pub fn cost(&self) -> usize {
        1 + self.vars.len()
            + self.globals.len()
            + self.cursors.len()
            + usize::from(self.item.is_some())
            + self.fields.len()
            + self.lengths.len()
    }
    pub fn project(&mut self, graph: &Graph<'_>, pc: usize) {
        self.vars.retain(|slot, _| graph.needed(pc, *slot));
        self.collect();
    }
    // Global cells and active iteration sources are roots even when their
    // spelling is dead in the caller. A later callee may still read them.
    pub fn collect(&mut self) {
        if self.fields.is_empty() && self.lengths.is_empty() {
            return;
        }
        let mut pending: Vec<_> = self
            .vars
            .values()
            .chain(self.globals.values())
            .filter_map(|v| v.reference())
            .chain(self.cursors.values().copied())
            .chain(self.item)
            .map(|r| r.id)
            .chain(self.roots.iter().copied())
            .collect();
        let mut keep = HashSet::new();
        while let Some(id) = pending.pop() {
            if keep.insert(id) {
                pending.extend(self.children(id).map(|(_, child)| child.id));
            }
        }
        self.fields.retain(|(id, _), _| keep.contains(id));
        self.lengths.retain(|id, _| keep.contains(id));
    }
    pub fn meet(&mut self, other: &Self) -> bool {
        let old = self.cost();
        self.vars.retain(|k, v| other.vars.get(k) == Some(v));
        self.globals.retain(|k, v| other.globals.get(k) == Some(v));
        self.cursors.retain(|k, v| other.cursors.get(k) == Some(v));
        if self.item != other.item {
            self.item = None;
        }
        self.fields.retain(|k, v| other.fields.get(k) == Some(v));
        self.lengths.retain(|k, v| other.lengths.get(k) == Some(v));
        self.cost() != old
    }
    pub fn pattern_values(
        &self,
        base: Fact,
        pattern: &crate::syntax::Pattern,
    ) -> crate::lexer::Result<Vec<Option<Known>>> {
        crate::syntax::PatternRead::select(&pattern.reads, base.map(Known::Ref), |parent, step| {
            if step.rest.is_some() || step.default.is_some() {
                return Ok(None);
            }
            let key = step
                .field
                .as_ref()
                .map_or(Part::Index(step.index), |n| Part::Field(n.as_str().into()));
            Ok(self.get(parent.and_then(Known::reference), key))
        })
    }
    pub fn get(&self, parent: Fact, key: Part) -> Option<Known> {
        self.fields.get(&(parent?.id, key)).copied()
    }
    pub fn lookup(&self, parent: Fact, key: Part) -> Fact {
        self.get(parent, key).and_then(Known::reference)
    }
    // Unknown subscript, but every possible successful read has the same
    // identity. An absent edge, even inside the interval, defeats the proof.
    pub fn uniform(&self, parent: Fact) -> Fact {
        let a = parent.filter(|a| a.kind == Kind::Array)?;
        let n = *self.lengths.get(&a.id)?;
        let first = self.lookup(parent, Part::Index(0))?;
        (n > 0
            && n <= self.fields.len()
            && (1..n).all(|i| self.lookup(parent, Part::Index(i)) == Some(first)))
        .then_some(first)
    }
    pub fn clear_heap(&mut self) {
        self.fields.clear();
        self.lengths.clear();
    }
    pub fn set(&mut self, id: Id, part: Part, value: Option<Known>) {
        // Small tuples often carry indices or flags. Do not duplicate a
        // large numeric table at every CFG node just to fold subscripts.
        // Reference edges are never capped. Losing a scalar fact must also
        // remove any previous reference in the overwritten slot.
        let keep =
            value.filter(|v| matches!(v, Known::Ref(_)) || !matches!(part, Part::Index(64..)));
        if let Some(v) = keep {
            self.fields.insert((id, part), v);
        } else {
            self.fields.remove(&(id, part));
        }
    }
    pub fn children(&self, id: Id) -> impl Iterator<Item = (&Part, Origin)> {
        self.fields
            .range((id, Part::Index(0))..)
            .take_while(move |((parent, _), _)| *parent == id)
            .filter_map(|((_, part), &value)| Some((part, value.reference()?)))
    }
    pub fn reaches(&self, from: Origin, target: Origin, candidates: &[Id]) -> bool {
        let mut work = vec![from.id];
        let mut visited = HashSet::new();
        while let Some(id) = work.pop() {
            if id == target.id {
                return true;
            }
            if visited.insert(id) {
                work.extend(self.children(id).map(|(_, child)| child.id));
            }
        }
        !candidates.is_empty() && candidates.iter().all(|id| visited.contains(id))
    }
}
